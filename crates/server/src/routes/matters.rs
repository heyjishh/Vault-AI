//! `/api/v1/matters/*` — matter workspaces: CRUD, document filing, the
//! living timeline (activity scoped to the matter) and the matter memory
//! (entities the matter's documents mention, key stats).

use axum::extract::{Path, State};
use axum::Json;
use legal_rag_auth::AuthUser;
use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::matters::Matter;
use crate::state::AppState;

fn not_found(what: &str) -> ApiError {
    legal_rag_common::Error::NotFound(what.to_string()).into()
}

fn forbidden(what: &str) -> ApiError {
    legal_rag_common::Error::Forbidden(what.to_string()).into()
}

fn is_admin(user: &legal_rag_auth::User) -> bool {
    user.role == "admin"
}

/// The caller's role in the matter's space, if any applies.
fn matter_role(state: &AppState, user: &legal_rag_auth::User, matter: &Matter) -> Option<String> {
    matter
        .space_id
        .as_ref()
        .and_then(|sid| state.spaces.get(sid))
        .and_then(|space| space.role_of(&user.id).map(|r| r.to_string()))
}

/// Read gate: spaceless briefs are open to every authenticated user;
/// space briefs require membership; tombstoned briefs (their Space
/// was deleted) are creator/admin only — never spaceless-open.
/// Denial is a 404 — a private brief's existence is itself confidential.
pub(crate) fn require_read(state: &AppState, user: &legal_rag_auth::User, matter: &Matter) -> Result<(), ApiError> {
    if is_admin(user)
        || (matter.is_tombstoned() && matter.created_by == user.email)
        || (!matter.is_tombstoned()
            && (matter.space_id.is_none() || matter_role(state, user, matter).is_some()))
    {
        Ok(())
    } else {
        Err(not_found("brief not found"))
    }
}

/// Edit gate: space briefs require editor+; tombstoned briefs are
/// creator/admin only (so the creator can reassign or delete them);
/// denial is a 404 when the caller cannot even read, a 403 when
/// they can read but not edit.
pub(crate) fn require_edit(state: &AppState, user: &legal_rag_auth::User, matter: &Matter) -> Result<(), ApiError> {
    require_read(state, user, matter)?;
    if matter.space_id.is_none()
        || is_admin(user)
        || (matter.is_tombstoned() && matter.created_by == user.email)
    {
        return Ok(());
    }
    match matter_role(state, user, matter) {
        Some(role) if crate::spaces::role_can_edit(&role) => Ok(()),
        _ => Err(forbidden("your role in this space is read-only")),
    }
}

/// Editor gate for filing a NEW brief into a space.
fn require_space_edit(state: &AppState, user: &legal_rag_auth::User, space_id: &str) -> Result<(), ApiError> {
    let space = state.spaces.get(space_id).ok_or_else(|| not_found("space not found"))?;
    if is_admin(user) {
        return Ok(());
    }
    match space.role_of(&user.id) {
        Some(role) if crate::spaces::role_can_edit(role) => Ok(()),
        Some(_) => Err(forbidden("your role in this space is read-only")),
        None => Err(not_found("space not found")),
    }
}

pub(crate) fn case_error(e: crate::spaces::CaseAccessError) -> ApiError {
    use crate::spaces::CaseAccessError::*;
    match e {
        NoSpace => forbidden(
            "assign this workspace to a Space before using case features",
        ),
        ReadOnly => forbidden("your role in this space is read-only"),
        FeeAccessDenied => forbidden(
            "fee access requires the Space owner or an editor granted fee access",
        ),
        // Same 404 as require_read: a private case's existence is
        // itself confidential.
        NotMember => not_found("brief not found"),
    }
}

/// Read gate for case data (parties, hearings, tasks, fees): Space
/// membership required, legacy spaceless matters denied with a plain
/// reason. Returns the caller's role. Every case endpoint calls this
/// or [`require_case_write`] — never `require_read`, whose legacy
/// rule would leak case data to every authenticated user.
pub(crate) fn require_case_read(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter: &Matter,
) -> Result<String, ApiError> {
    crate::spaces::case_access(&state.spaces, matter, &user.id).map_err(case_error)
}

/// Write gate for case data: editor/owner only, viewer read-only.
pub(crate) fn require_case_write(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter: &Matter,
) -> Result<String, ApiError> {
    crate::spaces::case_write_access(&state.spaces, matter, &user.id).map_err(case_error)
}

/// Case fields are case data: strip them from any matter response
/// when the caller fails the case gate (legacy spaceless matter,
/// non-member, admin without membership). The matter itself may
/// still be visible under the legacy rule; its case fields are not.
fn visible_matter(state: &AppState, user: &legal_rag_auth::User, mut matter: Matter) -> Matter {
    if require_case_read(state, user, &matter).is_err() {
        matter.case_number = None;
        matter.cnr = None;
        matter.court = None;
        matter.bench = None;
        matter.case_type = None;
        matter.stage = None;
        matter.filing_date = None;
        matter.responsible_user_id = None;
        matter.client_id = None;
        matter.cnr_court_level = None;
        matter.status_source = None;
        matter.status_checked_at = None;
        matter.status_checked_by = None;
        matter.last_order_date = None;
    }
    matter
}

/// Does this matter hold case data (fields or child records)? Such
/// a matter must stay in its Space: unfiling (or moving it to
/// another Space) would expose case data beyond the members who
/// were trusted with it.
fn holds_case_data(state: &AppState, matter: &Matter) -> bool {
    matter.has_case_fields() || state.cases.has_records(&matter.id)
}

/// Document visibility (audit finding 1): a caller may touch a
/// document only if it is corpus (S3-ingested, shared retrieval
/// material), theirs (uploaded_by), filed in a Space matter they
/// belong to, or they are admin. Filing in a spaceless matter —
/// including the shared default matter every upload lands in —
/// grants nothing; unowned non-corpus documents fail closed.
pub(crate) fn doc_visible(state: &AppState, user: &legal_rag_auth::User, doc_id: &str) -> bool {
    Visibility::of(state, user).visible_id(state, doc_id)
}

/// A caller's document-visibility universe, computed ONCE per
/// request (audit finding 12): the space-shared document set is
/// built in one pass over matters instead of rescanning every
/// matter (cloning each) for every document checked — that was
/// quadratic over the corpus registry on every Ask/dashboard.
pub(crate) struct Visibility {
    admin: bool,
    user_id: String,
    shared: std::collections::HashSet<String>,
}

impl Visibility {
    pub(crate) fn of(state: &AppState, user: &legal_rag_auth::User) -> Self {
        let roles = state.spaces.roles_for(&user.id);
        let shared = if roles.is_empty() {
            std::collections::HashSet::new()
        } else {
            state
                .matters
                .list()
                .into_iter()
                .filter(|m| m.space_id.as_deref().is_some_and(|sid| roles.contains_key(sid)))
                .flat_map(|m| m.document_ids)
                .collect()
        };
        Self { admin: is_admin(user), user_id: user.id.clone(), shared }
    }

    pub(crate) fn visible_info(&self, doc: &legal_rag_rag::DocumentInfo) -> bool {
        doc.is_corpus()
            || self.admin
            || doc.uploaded_by.as_deref() == Some(self.user_id.as_str())
            || self.shared.contains(&doc.id)
    }

    pub(crate) fn visible_id(&self, state: &AppState, doc_id: &str) -> bool {
        state.rag.with_document(doc_id, |d| self.visible_info(d)).unwrap_or(false)
    }
}

/// Edit/delete gate: owner, admin, or editor+ in a Space matter the
/// document is filed in. Corpus documents are admin-only here —
/// they are not Vault documents and no user edit route may touch
/// them. Read-only Space members can read, never delete/edit.
pub(crate) fn doc_editable(state: &AppState, user: &legal_rag_auth::User, doc_id: &str) -> bool {
    let Some(doc) = state.rag.doc_info(doc_id) else { return false };
    if doc.is_corpus() {
        return is_admin(user);
    }
    is_admin(user)
        || doc.uploaded_by.as_deref() == Some(user.id.as_str())
        || state
            .matters
            .matters_of_document(doc_id)
            .iter()
            .any(|m| {
                m.space_id.is_some()
                    && matter_role(state, user, m)
                        .map(|r| crate::spaces::role_can_edit(&r))
                        .unwrap_or(false)
            })
}

/// Owner-or-admin: the only callers who may grant a document to a
/// Space (attach/file/move). Mere visibility or Space-editor rights
/// must never re-share someone else's document (audit C3).
pub(crate) fn doc_owner_or_admin(state: &AppState, user: &legal_rag_auth::User, doc_id: &str) -> bool {
    is_admin(user)
        || state
            .rag
            .doc_info(doc_id)
            .map(|d| d.uploaded_by.as_deref() == Some(user.id.as_str()))
            .unwrap_or(false)
}

/// A matter as this caller may see it: document_ids filtered to
/// visible documents (audit I4 — raw ids enumerate others' uploads).
fn filtered_matter(state: &AppState, vis: &Visibility, mut matter: Matter) -> Matter {
    matter.document_ids.retain(|id| vis.visible_id(state, id));
    matter
}

/// Activity visibility (audit C2): Space members and admins see the
/// matter's whole history; on a spaceless/default matter a caller
/// sees only their own events — it holds every user's work.
fn activity_visible(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter: &Matter,
    e: &crate::activity::ActivityEvent,
) -> bool {
    is_admin(user)
        || (matter.space_id.is_some() && matter_role(state, user, matter).is_some())
        || e.user_id == user.id
        || e.user_email == user.email
}

fn visible_activity(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter: &Matter,
) -> Vec<crate::activity::ActivityEvent> {
    // Case activity (party names, hearing dates) is case data: a
    // caller who passes the legacy/admin activity rule but not the
    // case gate does not see those entries.
    let case_visible = require_case_read(state, user, matter).is_ok();
    // Fee audit (amounts) is stricter still: owner / granted
    // editor only, even though other case activity is member-wide.
    let fee_visible =
        crate::spaces::fee_access(&state.spaces, matter, &user.id).is_ok();
    state
        .activity
        .for_matter(&matter.id, 10_000)
        .into_iter()
        .filter(|e| {
            activity_visible(state, user, matter, e)
                && (case_visible || !e.kind.starts_with("case"))
                && (fee_visible || e.kind != "case_fee")
        })
        .collect()
}

/// Does this matter hold documents or activity belonging to someone
/// else? Corpus filings belong to nobody. Unknown ids fail closed.
fn holds_others_content(state: &AppState, user: &legal_rag_auth::User, matter: &Matter) -> bool {
    matter.document_ids.iter().any(|id| match state.rag.doc_info(id) {
        Some(d) => !d.is_corpus() && d.uploaded_by.as_deref() != Some(user.id.as_str()),
        None => true,
    }) || state
        .activity
        .for_matter(&matter.id, 10_000)
        .iter()
        .any(|e| e.user_id != user.id && e.user_email != user.email)
}

/// Rename/delete/edit guard for spaceless matters (audit I16):
/// creator only, and only while it holds nobody else's documents
/// or history; otherwise admin-only.
fn require_spaceless_own(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter: &Matter,
) -> Result<(), ApiError> {
    if is_admin(user)
        || (matter.created_by == user.email && !holds_others_content(state, user, matter))
    {
        Ok(())
    } else {
        Err(forbidden(
            "only the workspace creator (while it holds no one else's documents or history) or an admin can change a spaceless workspace",
        ))
    }
}

/// Space-move guard (audit C1): moving a matter re-shares every
/// document filed in it, so the source side needs Space owner, or
/// for a spaceless/tombstoned matter admin / creator-or-doc-owner
/// with nobody else's content. The default matter never moves
/// except by admin.
/// Target-side editor+ is checked separately.
fn require_space_move(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter: &Matter,
) -> Result<(), ApiError> {
    if is_admin(user) {
        return Ok(());
    }
    let ok = match &matter.space_id {
        // Recovery: the creator may reassign their tombstoned brief
        // only while it holds nobody else's content — otherwise the
        // move re-shares others' documents (or, to spaceless, exposes
        // the matter metadata); admin-only then, as for spaceless.
        Some(_) if matter.is_tombstoned() => {
            matter.created_by == user.email && !holds_others_content(state, user, matter)
        }
        Some(_) => matter_role(state, user, matter).as_deref() == Some(crate::spaces::ROLE_OWNER),
        None => {
            !matter.is_default
                && !holds_others_content(state, user, matter)
                && (matter.created_by == user.email || !matter.document_ids.is_empty())
        }
    };
    if ok {
        Ok(())
    } else {
        Err(forbidden(
            "moving a workspace between Spaces requires the Space owner (or, for a spaceless workspace holding only your documents, its creator/doc owner, or an admin)",
        ))
    }
}

/// Filing-change gate (attach/detach/upload-into/agent-file): who
/// may change which documents a matter holds. Space matters use
/// the editor+ gate (tombstoned: creator/admin via require_edit).
/// A spaceless matter is its creator's (or admin's) to curate —
/// anyone else attaching their document locks the creator out of
/// rename/delete (holds-others guard) and detaching removes
/// others' filings. The shared default matter is the exception:
/// its owner-of-the-document may attach/detach their own document
/// (`doc_id: None` = a brand-new upload the caller will own).
pub(crate) fn require_filing_change(
    state: &AppState,
    user: &legal_rag_auth::User,
    matter: &Matter,
    doc_id: Option<&str>,
) -> Result<(), ApiError> {
    if matter.space_id.is_some() {
        return require_edit(state, user, matter);
    }
    if is_admin(user) || matter.created_by == user.email {
        return Ok(());
    }
    if matter.is_default
        && doc_id.map(|id| doc_owner_or_admin(state, user, id)).unwrap_or(true)
    {
        return Ok(());
    }
    Err(forbidden(
        "only the workspace creator or an admin can change which documents a spaceless workspace holds",
    ))
}

/// Every document id this caller may touch: corpus + theirs +
/// Space-shared. This is the unscoped-Ask universe — retrieval is
/// never handed `None` (the whole index, all users) for a user.
pub(crate) fn visible_doc_ids(state: &AppState, user: &legal_rag_auth::User) -> Vec<String> {
    let vis = Visibility::of(state, user);
    state.rag.document_ids_matching(|doc| vis.visible_info(doc))
}

/// Corpus-only ids (alerts/background legs with no caller user).
pub(crate) fn corpus_doc_ids(state: &AppState) -> Vec<String> {
    state.rag.document_ids_matching(|doc| doc.is_corpus())
}

/// Resolve a matter id to its document ids for retrieval scoping,
/// enforcing the matter's space boundary for this caller.
pub fn scope_docs(
    state: &AppState,
    matter_id: &str,
    user: &legal_rag_auth::User,
) -> Result<Vec<String>, ApiError> {
    let matter = state
        .matters
        .get(matter_id)
        .ok_or_else(|| not_found("brief not found"))?;
    require_read(state, user, &matter)?;
    // A spaceless/default matter holds every user's uploads: the
    // retrieval scope is only the documents this caller may touch.
    let vis = Visibility::of(state, user);
    Ok(matter
        .document_ids
        .into_iter()
        .filter(|id| vis.visible_id(state, id))
        .collect())
}

#[derive(Serialize)]
pub struct MatterSummary {
    #[serde(flatten)]
    pub matter: Matter,
    pub document_count: usize,
    pub activity_count: usize,
}

fn summarize(state: &AppState, user: &legal_rag_auth::User, vis: &Visibility, matter: Matter) -> MatterSummary {
    let activity_count = visible_activity(state, user, &matter).len();
    let matter = visible_matter(state, user, filtered_matter(state, vis, matter));
    MatterSummary {
        document_count: matter.document_ids.len(),
        activity_count,
        matter,
    }
}

/// List the matters this caller may see, most recently active first.
/// Space briefs the caller does not belong to are filtered out.
pub async fn list_matters(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> Json<Vec<MatterSummary>> {
    let roles = state.spaces.roles_for(&user.id);
    let vis = Visibility::of(&state, &user);
    Json(
        state
            .matters
            .list()
            .into_iter()
            .filter(|m| {
                (m.is_tombstoned() && m.created_by == user.email)
                    || (!m.is_tombstoned()
                        && crate::spaces::can_read(m.space_id.as_deref(), &roles, is_admin(&user)))
                    || is_admin(&user)
            })
            .map(|m| summarize(&state, &user, &vis, m))
            .collect(),
    )
}

#[derive(Deserialize)]
pub struct CreateMatterRequest {
    pub title: String,
    pub client: Option<String>,
    pub kind: Option<String>,
    pub notes: Option<String>,
    /// File the new brief into this Space (requires editor+ there).
    pub space_id: Option<String>,
}

/// Create a matter workspace.
pub async fn create_matter(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<CreateMatterRequest>,
) -> Result<Json<Matter>, ApiError> {
    let guard = state.cases.mutation_guard();
    if body.title.trim().is_empty() {
        return Err(
            legal_rag_common::Error::BadRequest("matter title is empty".to_string()).into(),
        );
    }
    let space_id = body
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    if let Some(sid) = &space_id {
        require_space_edit(&state, &user, sid)?;
    }
    let matter = state.matters.create(
        body.title.trim(),
        body.client.as_deref().unwrap_or("").trim(),
        body.kind.as_deref().unwrap_or("General").trim(),
        body.notes.as_deref().unwrap_or(""),
        &user.email,
        space_id,
    )
    .map_err(crate::error::storage)?;
    drop(guard);
    Ok(Json(visible_matter(&state, &user, matter)))
}

#[derive(Serialize)]
pub struct MatterDetail {
    #[serde(flatten)]
    pub matter: Matter,
    pub documents: Vec<legal_rag_rag::DocumentInfo>,
}

/// One matter with its filed documents.
pub async fn get_matter(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<MatterDetail>, ApiError> {
    let matter = state.matters.get(&id).ok_or_else(|| not_found("brief not found"))?;
    require_read(&state, &user, &matter)?;
    let vis = Visibility::of(&state, &user);
    let documents = matter
        .document_ids
        .iter()
        .filter(|doc_id| vis.visible_id(&state, doc_id))
        .filter_map(|doc_id| state.rag.doc_info(doc_id))
        .collect();
    let matter = visible_matter(&state, &user, filtered_matter(&state, &vis, matter));
    Ok(Json(MatterDetail { matter, documents }))
}

#[derive(Deserialize)]
pub struct UpdateMatterRequest {
    /// Optimistic locking: the `updated_at` the editor opened.
    /// A mismatch is a plain 409, never a silent overwrite.
    pub expected_updated_at: Option<chrono::DateTime<chrono::Utc>>,
    pub title: Option<String>,
    pub client: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub notes: Option<String>,
    /// Move the brief: a space id files it there (editor+ required),
    /// an empty string moves it out of any space, absent = unchanged.
    /// Refused while the matter holds case data.
    pub space_id: Option<String>,
    /// Case fields (Phase 1): absent = unchanged, null = clear.
    /// Setting any of them requires case write access (Space
    /// editor/owner; legacy spaceless matters are refused).
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub case_number: Option<Option<String>>,
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub cnr: Option<Option<String>>,
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub court: Option<Option<String>>,
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub bench: Option<Option<String>>,
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub case_type: Option<Option<String>>,
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub stage: Option<Option<String>>,
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub filing_date: Option<Option<chrono::DateTime<chrono::Utc>>>,
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub responsible_user_id: Option<Option<String>>,
    /// Linked client (Phase 2): must name a client in the matter's
    /// (target) Space; null unlinks. Case-write gated like the rest.
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub client_id: Option<Option<String>>,
    /// Which official eCourts portal this CNR belongs to:
    /// district | high_court (Phase 4 Task 16).
    #[serde(default, deserialize_with = "crate::routes::cases::double_option")]
    pub cnr_court_level: Option<Option<String>>,
}

/// Update matter fields (title, client, kind, status, notes, space).
pub async fn update_matter(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<UpdateMatterRequest>,
) -> Result<Json<Matter>, ApiError> {
    let guard = state.cases.mutation_guard();
    if let Some(status) = &body.status {
        if !["Active", "On hold", "Closed"].contains(&status.as_str()) {
            return Err(legal_rag_common::Error::BadRequest(format!(
                "unknown matter status: {status}"
            ))
            .into());
        }
    }
    let matter = state.matters.get(&id).ok_or_else(|| not_found("brief not found"))?;
    require_edit(&state, &user, &matter)?;
    if let Some(expected) = body.expected_updated_at {
        if expected != matter.updated_at {
            return Err(legal_rag_common::Error::Conflict(
                "This workspace changed since you opened it — reload and try again."
                    .to_string(),
            )
            .into());
        }
    }
    let space: Option<Option<String>> = match &body.space_id {
        None => None,
        Some(s) if s.trim().is_empty() => Some(None),
        Some(s) => Some(Some(s.trim().to_string())),
    };
    // Unfiling — or moving to a different Space — a matter that
    // holds case data would expose that data beyond the Space
    // members trusted with it. Refuse before any mutation.
    if let Some(target) = &space {
        if target.as_deref() != matter.space_id.as_deref() && holds_case_data(&state, &matter) {
            return Err(forbidden(
                "a workspace with case data cannot be moved out of its Space",
            ));
        }
    }
    if let Some(target) = &space {
        if *target != matter.space_id {
            require_space_move(&state, &user, &matter)?;
            if let Some(sid) = target {
                require_space_edit(&state, &user, sid)?;
            }
        }
    }
    let mut case_fields = crate::matters::CaseFieldUpdate {
        case_number: body.case_number,
        cnr: body.cnr,
        court: body.court,
        bench: body.bench,
        case_type: body.case_type,
        stage: body.stage,
        filing_date: body.filing_date,
        responsible_user_id: body.responsible_user_id,
        client_id: body.client_id,
        cnr_court_level: body.cnr_court_level,
        // The status stamp is set only by manual import.
        ..Default::default()
    };
    let has_case_fields = !case_fields.is_empty();
    // Status of a case matter is case data: changing it requires
    // case-write, with no admin bypass (I4). Reopening a Closed
    // case goes through this same gate.
    if let Some(status) = &body.status {
        if *status != matter.status && holds_case_data(&state, &matter) {
            require_case_write(&state, &user, &matter)?;
        }
    }
    // Case-field writes on a Closed case are refused plainly:
    // reopen first (I8). Status-only PATCHes (the reopen) pass.
    if has_case_fields && matter.status == "Closed" {
        return Err(forbidden(
            "This case is Closed — reopen it (set its status to Active) before making changes.",
        ));
    }
    if has_case_fields {
        match &space {
            // Moving into a Space in the same PATCH that first sets
            // case fields: editor+ in the target (checked above via
            // require_space_edit) is the case-write gate; the old
            // spaceless/other-Space gate would deadlock the combined
            // request. Existing case data cannot move at all (above).
            Some(Some(sid)) if Some(sid.as_str()) != matter.space_id.as_deref() => {
                // Actual editor/owner membership in the target is
                // required: an admin who is not a member must not
                // gain case access by moving + setting fields (I4).
                let member_editor = state.spaces.get(sid)
                    .and_then(|sp| sp.role_of(&user.id).map(|r| r.to_string()))
                    .map(|r| crate::spaces::role_can_edit(&r))
                    .unwrap_or(false);
                if !member_editor {
                    return Err(forbidden(
                        "setting case fields requires editor or owner membership in the target Space",
                    ));
                }
            }
            Some(None) if matter.space_id.is_some() => {
                return Err(forbidden(
                    "assign this workspace to a Space before using case features",
                ));
            }
            _ => { require_case_write(&state, &user, &matter)?; }
        }
    }
    // Case-field values are checked, not stored raw: lengths, CNR
    // shape (16 alphanumeric), a sane filing-date range, and a
    // responsible person who is actually in the (target) Space.
    // Court/stage/case_type are free text by design — no fixed
    // vocabulary covers Indian courts and stages — so they are
    // length-capped, not enumerated.
    {
        fn bad(msg: String) -> ApiError {
            legal_rag_common::Error::BadRequest(msg).into()
        }
        let fields: [(&str, &Option<Option<String>>); 9] = [
            ("case_number", &case_fields.case_number),
            ("cnr", &case_fields.cnr),
            ("court", &case_fields.court),
            ("bench", &case_fields.bench),
            ("case_type", &case_fields.case_type),
            ("stage", &case_fields.stage),
            ("responsible_user_id", &case_fields.responsible_user_id),
            ("client_id", &case_fields.client_id),
            ("cnr_court_level", &case_fields.cnr_court_level),
        ];
        for (name, value) in fields {
            if let Some(Some(v)) = value {
                if v.trim().chars().count() > 500 {
                    return Err(bad(format!("{name} is too long (max 500 characters)")));
                }
            }
        }
        // CNR: normalise (spaces/hyphens stripped, uppercased)
        // and shape-validate; blank clears. Shape only — never a
        // claim the case exists on eCourts.
        if let Some(Some(cnr)) = &case_fields.cnr {
            if cnr.trim().is_empty() {
                case_fields.cnr = Some(None);
            } else {
                match crate::matters::normalise_cnr(cnr) {
                    Some(normalised) => case_fields.cnr = Some(Some(normalised)),
                    None => return Err(bad(
                        "cnr must be a 16-character CNR like DLHC010012342027 \
                         (4 letters, then 12 digits)".to_string())),
                }
            }
        }
        if let Some(Some(level)) = &case_fields.cnr_court_level {
            let level = level.trim();
            if level.is_empty() {
                case_fields.cnr_court_level = Some(None);
            } else if !["district", "high_court"].contains(&level) {
                return Err(bad(
                    "cnr_court_level must be district or high_court".to_string()));
            } else {
                case_fields.cnr_court_level = Some(Some(level.to_string()));
            }
        }
        if let Some(Some(filing)) = &case_fields.filing_date {
            use chrono::Datelike;
            if !(1900..=2100).contains(&filing.year()) {
                return Err(bad("filing_date is not a sane date".to_string()));
            }
        }
        if let Some(Some(responsible)) = &case_fields.responsible_user_id {
            let responsible = responsible.trim();
            if !responsible.is_empty() {
                let effective_space = match &space {
                    Some(Some(sid)) => Some(sid.as_str()),
                    Some(None) => None,
                    None => matter.space_id.as_deref(),
                };
                let role = effective_space
                    .and_then(|sid| state.spaces.get(sid))
                    .and_then(|sp| sp.role_of(responsible).map(|r| r.to_string()));
                match role.as_deref() {
                    None => {
                        return Err(bad(
                            "responsible person must be a member of this Space".to_string(),
                        ));
                    }
                    Some(crate::spaces::ROLE_VIEWER) => {
                        return Err(bad(
                            "responsible person cannot be a viewer — viewers are read-only; assign an editor or the Space owner".to_string(),
                        ));
                    }
                    Some(_) => {}
                }
            }
        }
    }
    // A linked client must exist in the matter's (target) Space.
    // Unknown and other-Space ids get the same 400, so the response
    // never confirms a client exists in a Space the caller is not in.
    if let Some(Some(client_id)) = &case_fields.client_id {
        let client_id = client_id.trim();
        if !client_id.is_empty() {
            let effective_space = match &space {
                Some(Some(sid)) => Some(sid.as_str()),
                Some(None) => None,
                None => matter.space_id.as_deref(),
            };
            let ok = state.cases.get_client(client_id)
                .is_some_and(|c| Some(c.space_id.as_str()) == effective_space);
            if !ok {
                return Err(legal_rag_common::Error::BadRequest(
                    "client not found in this Space".to_string(),
                )
                .into());
            }
        }
    }
    // Relink/unlink guard (R10): invoices billed to another
    // client pin the link — relinking would strand them under
    // the wrong client with nothing warning. Void+delete those
    // invoices first (the A9 exit), then relink.
    let mut client_text = body.client.clone();
    if let Some(new_client) = &case_fields.client_id {
        let new_id = new_client.as_deref().map(str::trim)
            .filter(|v| !v.is_empty());
        if new_id != matter.client_id.as_deref() {
            let pinned = state.cases
                .count_invoices_for_matter_other_client(&id, new_id);
            if pinned > 0 {
                return Err(legal_rag_common::Error::Conflict(format!(
                    "this workspace has {pinned} invoice(s) billed to another client — void and delete them before changing the linked client"
                )).into());
            }
        }
        // Display text follows the link unless the caller sent
        // its own: link shows the client's name, unlink clears
        // it (no stale "Dear …" in client-update drafts).
        if client_text.is_none() {
            client_text = Some(match new_id {
                Some(cid) => state.cases.get_client(cid)
                    .map(|c| c.name).unwrap_or_default(),
                None => String::new(),
            });
        }
    }
    let edits_fields = body.title.is_some()
        || body.client.is_some()
        || body.kind.is_some()
        || body.status.is_some()
        || body.notes.is_some();
    if edits_fields && matter.space_id.is_none() {
        require_spaceless_own(&state, &user, &matter)?;
    }
    let updated = state
        .matters
        .update(&id, body.title, client_text, body.kind, body.status, body.notes, space, case_fields)
        .map_err(crate::error::storage)?
        .ok_or_else(|| not_found("brief not found"))?;
    drop(guard);
    if has_case_fields {
        if let Err(e) = state.activity.record(
            crate::activity::ActivityEvent::new(
                &user.id,
                &user.email,
                "case",
                "Case details updated",
                &updated.title,
                "",
                0,
                0,
            )
            .with_matter(Some(id.clone()))
            .with_space(updated.space_id.clone()),
        ) {
            tracing::error!(error = %e, "case audit record not persisted");
        }
    }
    Ok(Json(visible_matter(
        &state,
        &user,
        filtered_matter(&state, &Visibility::of(&state, &user), updated),
    )))
}

/// Delete a matter workspace. Its documents stay in the vault: any
/// document that was filed ONLY here is re-filed into the default
/// brief (the brief-only vault has no unfiled state — a document
/// must always be reachable inside some brief). Its HISTORY goes
/// with it (Piece 27): every activity entry scoped to this brief —
/// Ask, Interact, research, draft, upload — is permanently removed,
/// so a deleted brief leaves nothing restorable in the Dashboard
/// history. Payment and token-usage records are NOT history: they
/// live in the billing/usage stores, which this never touches.
pub async fn delete_matter(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _guard = state.cases.mutation_guard(); // held across the whole cascade
    let matter = state.matters.get(&id).ok_or_else(|| not_found("brief not found"))?;
    if holds_case_data(&state, &matter) {
        // Deletion cascades case records (incl. limitation tasks) and
        // wipes Activity: Space owner only, no admin bypass.
        require_read(&state, &user, &matter)?;
        if matter_role(&state, &user, &matter).as_deref() != Some(crate::spaces::ROLE_OWNER) {
            return Err(forbidden(
                "only the Space owner can delete a workspace holding case data",
            ));
        }
    } else {
        require_edit(&state, &user, &matter)?;
    }
    if matter.is_default {
        return Err(legal_rag_common::Error::BadRequest(
            "the default brief cannot be deleted".to_string(),
        )
        .into());
    }
    if matter.space_id.is_none() {
        require_spaceless_own(&state, &user, &matter)?;
    }
    // Invoices/payments are money history: deleting the workspace
    // must not orphan or cascade-delete them (checked before any
    // delete lands, under the same mutation lock).
    if state.cases.has_invoices_for_matter(&id) {
        return Err(legal_rag_common::Error::Conflict(
            "this workspace has client invoices — it cannot be deleted while they exist (void invoices can be deleted from the Fees tab)"
                .to_string(),
        )
        .into());
    }
    // Uninvoiced fees are billing history (A7): refuse with the
    // count instead of cascade-deleting them and their audit.
    let fees = state.cases.count_uninvoiced_fees(&id);
    if fees > 0 {
        return Err(legal_rag_common::Error::Conflict(format!(
            "this workspace has {fees} uninvoiced fee entr{} — invoice or delete them in the Fees tab before deleting the workspace",
            if fees == 1 { "y" } else { "ies" }
        ))
        .into());
    }
    let filed = matter.document_ids.clone();
    state.matters.delete(&id).map_err(crate::error::storage)?;
    state.cases.delete_for_matter(&id).map_err(crate::error::storage)?;
    let adopted = state
        .matters
        .adopt_unfiled(&filed)
        .map_err(crate::error::storage)?;
    let history_removed = state
        .activity
        .remove_for_matter(&id)
        .map_err(crate::error::storage)?;
    tracing::info!(
        history_removed,
        documents_rehomed = adopted,
        brief = %id,
        "deleted workspace: history removed, orphaned documents re-filed into the default workspace"
    );
    Ok(Json(serde_json::json!({
        "deleted": true,
        "history_removed": history_removed,
        "documents_rehomed": adopted,
    })))
}

#[derive(Deserialize)]
pub struct AttachRequest {
    pub doc_id: String,
}

/// File an existing vault document under this matter.
pub async fn attach_document(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<AttachRequest>,
) -> Result<Json<Matter>, ApiError> {
    // Same lock as matter/Space deletion and membership changes:
    // the filing gate check and the filing cannot interleave (I6).
    let _guard = state.cases.mutation_guard();
    let matter = state.matters.get(&id).ok_or_else(|| not_found("brief not found"))?;
    require_filing_change(&state, &user, &matter, Some(&body.doc_id))?;
    if !doc_visible(&state, &user, &body.doc_id) {
        return Err(not_found("document not found"));
    }
    // Filing into a Space matter grants every member read (editors
    // edit/delete): only the document owner or an admin may grant.
    if matter.space_id.is_some() && !doc_owner_or_admin(&state, &user, &body.doc_id) {
        return Err(forbidden(
            "only the document owner can file it into a Space workspace",
        ));
    }
    state
        .matters
        .add_document(&id, &body.doc_id)
        .map_err(crate::error::storage)?
        .map(|m| Json(visible_matter(&state, &user, filtered_matter(&state, &Visibility::of(&state, &user), m))))
        .ok_or_else(|| not_found("brief not found"))
}

/// Remove a document from this matter (the document itself is
/// kept). If this was the document's only filing, it is re-filed
/// into the default brief — the brief-only vault has no unfiled
/// state, so detaching can never make a document unreachable.
/// (Detaching from the default brief itself is therefore a no-op
/// for the filing: the document stays in the default brief.)
pub async fn detach_document(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, doc_id)): Path<(String, String)>,
) -> Result<Json<Matter>, ApiError> {
    let _guard = state.cases.mutation_guard();
    let matter = state.matters.get(&id).ok_or_else(|| not_found("brief not found"))?;
    require_filing_change(&state, &user, &matter, Some(&doc_id))?;
    if state.rag.doc_info(&doc_id).is_some() && !doc_visible(&state, &user, &doc_id) {
        return Err(not_found("document not found"));
    }
    state
        .matters
        .remove_document(&id, &doc_id)
        .map_err(crate::error::storage)?
        .ok_or_else(|| not_found("brief not found"))?;
    state
        .matters
        .adopt_unfiled(std::slice::from_ref(&doc_id))
        .map_err(crate::error::storage)?;
    // Return the post-state brief (re-filing may have restored the
    // document to this very brief, when it is the default).
    state
        .matters
        .get(&id)
        .map(|m| Json(visible_matter(&state, &user, filtered_matter(&state, &Visibility::of(&state, &user), m))))
        .ok_or_else(|| not_found("brief not found"))
}

#[derive(Serialize)]
pub struct TimelineItem {
    pub at: chrono::DateTime<chrono::Utc>,
    /// activity kind (query/research/…) or system kind (created/document).
    pub kind: String,
    pub title: String,
    pub detail: String,
    pub excerpt: String,
    pub citations: usize,
    pub tokens: u64,
    pub user_email: String,
    /// Piece 33: the backing activity entry's id, present only on
    /// activity-backed items — those are the deletable history
    /// entries. System items (document filings, brief creation) have
    /// no history entry behind them and carry no id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// The matter's living history: everything done inside it, plus document
/// filings and its own creation, newest first.
pub async fn matter_timeline(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Vec<TimelineItem>>, ApiError> {
    let matter = state.matters.get(&id).ok_or_else(|| not_found("brief not found"))?;
    require_read(&state, &user, &matter)?;
    let mut items: Vec<TimelineItem> = visible_activity(&state, &user, &matter)
        .into_iter()
        .take(200)
        .map(|e| TimelineItem {
            at: e.created_at,
            kind: e.kind,
            title: e.title,
            detail: e.detail,
            excerpt: e.result_excerpt,
            citations: e.citations,
            tokens: e.tokens,
            user_email: e.user_email,
            id: Some(e.id),
        })
        .collect();
    for doc_id in &matter.document_ids {
        if !doc_visible(&state, &user, doc_id) {
            continue;
        }
        if let Some(doc) = state.rag.doc_info(doc_id) {
            items.push(TimelineItem {
                at: doc.ingested_at,
                kind: "document".to_string(),
                title: doc.title.clone(),
                detail: "filed in this workspace".to_string(),
                excerpt: format!("{} chunks · {} chars", doc.chunks, doc.chars),
                citations: 0,
                tokens: 0,
                user_email: String::new(),
                id: None,
            });
        }
    }
    items.push(TimelineItem {
        at: matter.created_at,
        kind: "created".to_string(),
        title: format!("Workspace opened: {}", matter.title),
        detail: matter.kind.clone(),
        excerpt: String::new(),
        citations: 0,
        tokens: 0,
        user_email: if is_admin(&user)
            || matter.created_by == user.email
            || (matter.space_id.is_some() && matter_role(&state, &user, &matter).is_some())
        {
            matter.created_by.clone()
        } else {
            String::new()
        },
        id: None,
    });
    items.sort_by(|a, b| b.at.cmp(&a.at));
    items.truncate(200);
    Ok(Json(items))
}

#[derive(Serialize)]
pub struct MatterEntity {
    pub name: String,
    pub kind: String,
    pub mentions: usize,
}

#[derive(Serialize)]
pub struct MatterMemory {
    pub document_count: usize,
    pub chunk_count: usize,
    pub entities: Vec<MatterEntity>,
    pub activity_count: usize,
    pub last_activity_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The matter's living memory: what its documents are about (entities by
/// mention count), corpus weight, and how much work has happened in it.
pub async fn matter_memory(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<MatterMemory>, ApiError> {
    let matter = state.matters.get(&id).ok_or_else(|| not_found("brief not found"))?;
    require_read(&state, &user, &matter)?;
    let mut chunk_ids: std::collections::HashSet<String> = Default::default();
    let mut chunk_count = 0usize;
    let mut document_count = 0usize;
    for doc_id in &matter.document_ids {
        if !doc_visible(&state, &user, doc_id) {
            continue;
        }
        if let Some(doc) = state.rag.doc_info(doc_id) {
            document_count += 1;
            chunk_count += doc.chunks;
            chunk_ids.extend(doc.chunk_ids.iter().cloned());
        }
    }
    let mut entities: Vec<MatterEntity> = Vec::new();
    if !chunk_ids.is_empty() {
        for entity in state.graph.all_entities().await? {
            let mentions = entity
                .chunk_ids
                .iter()
                .filter(|c| chunk_ids.contains(*c))
                .count();
            if mentions > 0 {
                entities.push(MatterEntity {
                    name: entity.name,
                    kind: entity.kind,
                    mentions,
                });
            }
        }
        entities.sort_by(|a, b| b.mentions.cmp(&a.mentions));
        entities.truncate(30);
    }
    let activity = visible_activity(&state, &user, &matter);
    Ok(Json(MatterMemory {
        document_count,
        chunk_count,
        entities,
        activity_count: activity.len(),
        last_activity_at: activity.first().map(|e| e.created_at),
    }))
}

#[cfg(test)]
mod access_tests {
    use super::*;

    struct Fixture {
        state: AppState,
        base: String,
        admin_token: String,
        a: legal_rag_auth::User,
        a_token: String,
        b: legal_rag_auth::User,
        b_token: String,
        doc_a: String,
        doc_b: String,
        doc_corpus: String,
        default_matter: String,
    }

    async fn seed(state: &AppState, name: &str, text: &str, owner: Option<&str>, corpus: bool) -> String {
        let uri = corpus.then(|| format!("s3://corpus-bucket/{name}"));
        let report = state
            .rag
            .process_document_complete_with_password(name, text.as_bytes(), None, None, None, uri)
            .await
            .unwrap();
        if let Some(owner) = owner {
            assert!(state.rag.set_document_owner(&report.doc_id, owner));
        }
        report.doc_id
    }

    async fn fixture() -> Fixture {
        let (state, admin_token) = crate::state::test_support::test_state(false);
        let (a, a_tokens) = state.auth.register("a@access.test", "access-test-password").unwrap();
        let (b, b_tokens) = state.auth.register("b@access.test", "access-test-password").unwrap();
        let doc_a = seed(&state, "a-secret.txt", "Zqxalpha confidential merger terms for Alpha Holdings.", Some(&a.id), false).await;
        let doc_b = seed(&state, "b-note.txt", "Bravo own note about tenancy deposits.", Some(&b.id), false).await;
        let doc_corpus = seed(&state, "corpus.txt", "Corpus judgment on section 34 arbitration timelines.", None, true).await;
        // Prod shape: uploads are filed in the shared default (spaceless)
        // matter; corpus stays unfiled.
        let default_matter = state.matters.ensure_default(&[doc_a.clone(), doc_b.clone()]).unwrap();
        let app = crate::routes::router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Fixture {
            state,
            base: format!("http://{addr}"),
            admin_token,
            a,
            a_token: a_tokens.access_token,
            b,
            b_token: b_tokens.access_token,
            doc_a,
            doc_b,
            doc_corpus,
            default_matter,
        }
    }

    #[tokio::test]
    async fn doc_visible_is_corpus_own_or_space_only() {
        let f = fixture().await;
        assert!(doc_visible(&f.state, &f.b, &f.doc_corpus), "corpus visible to all");
        assert!(doc_visible(&f.state, &f.b, &f.doc_b), "own visible");
        assert!(!doc_visible(&f.state, &f.b, &f.doc_a), "other user's doc in default matter must not leak");
        assert!(doc_visible(&f.state, &f.a, &f.doc_a));
        // Filed in a Space matter B belongs to: visible to B.
        let space = f.state.spaces.create("Team", &f.a.id, &f.a.email).unwrap();
        f.state.spaces.upsert_member(&space.id, &f.b.id, &f.b.email, "viewer").unwrap();
        let matter = f.state.matters.create("Shared", "", "General", "", &f.a.email, Some(space.id)).unwrap();
        f.state.matters.add_document(&matter.id, &f.doc_a).unwrap();
        assert!(doc_visible(&f.state, &f.b, &f.doc_a), "space-filed doc visible to member");
    }

    #[tokio::test]
    async fn unscoped_ask_scope_is_corpus_plus_mine() {
        let f = fixture().await;
        let scope = crate::routes::knowledge::doc_scope(&f.state, &None, &f.b).ok().unwrap().expect("unscoped Ask must carry an explicit scope");
        assert!(scope.contains(&f.doc_corpus) && scope.contains(&f.doc_b), "{scope:?}");
        assert!(!scope.contains(&f.doc_a), "other user's doc in Ask scope: {scope:?}");
        // Matter scope is filtered the same way.
        let matter_scope = scope_docs(&f.state, &f.default_matter, &f.b).ok().unwrap();
        assert!(matter_scope.contains(&f.doc_b) && !matter_scope.contains(&f.doc_a), "{matter_scope:?}");
        // HTTP Ask as B must not cite A's document.
        let resp = reqwest::Client::new()
            .post(format!("{}/api/v1/knowledge/query", f.base))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"query": "Zqxalpha confidential merger terms"}))
            .send().await.unwrap().text().await.unwrap();
        assert!(!resp.contains("a-secret") && !resp.contains("Zqxalpha confidential"), "Ask leaked: {resp}");
    }

    #[tokio::test]
    async fn cross_user_vault_search_delete_and_meta_denied() {
        let f = fixture().await;
        let client = reqwest::Client::new();
        let hits: serde_json::Value = client
            .get(format!("{}/api/v1/vault/search?q=Zqxalpha", f.base))
            .bearer_auth(&f.b_token)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(hits.as_array().map(|a| a.len()), Some(0), "search leaked: {hits}");
        let resp = client
            .delete(format!("{}/api/v1/vault/documents/{}", f.base, f.doc_a))
            .bearer_auth(&f.b_token).send().await.unwrap();
        assert_eq!(resp.status(), 404, "cross-user delete");
        assert!(f.state.rag.doc_info(&f.doc_a).is_some(), "doc must survive");
        let resp = client
            .patch(format!("{}/api/v1/vault/documents/{}/metadata", f.base, f.doc_a))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"jurisdiction": "MH"}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 404, "cross-user metadata edit");
        // Own search + meta still work.
        let hits: serde_json::Value = client
            .get(format!("{}/api/v1/vault/search?q=Zqxalpha", f.base))
            .bearer_auth(&f.a_token)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(hits.as_array().map(|a| a.len()), Some(1), "own search: {hits}");
        let resp = client
            .patch(format!("{}/api/v1/vault/documents/{}/metadata", f.base, f.doc_a))
            .bearer_auth(&f.a_token)
            .json(&serde_json::json!({"jurisdiction": "MH"}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "own metadata edit");
    }

    #[tokio::test]
    async fn mcp_is_scoped_to_the_caller() {
        let f = fixture().await;
        let client = reqwest::Client::new();
        let call = |name: &'static str, args: serde_json::Value| {
            let client = client.clone();
            let base = f.base.clone();
            let token = f.b_token.clone();
            async move {
                client.post(format!("{base}/mcp")).bearer_auth(token)
                    .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}}))
                    .send().await.unwrap().text().await.unwrap()
            }
        };
        let listed = call("list_workspace", serde_json::json!({})).await;
        assert!(!listed.contains(&f.doc_a) && !listed.contains("a-secret"), "list leaked: {listed}");
        assert!(listed.contains(&f.doc_b), "own doc missing: {listed}");
        let read = call("read_document", serde_json::json!({"doc_id": f.doc_a})).await;
        assert!(!read.contains("Zqxalpha"), "read leaked: {read}");
        let read_own = call("read_document", serde_json::json!({"doc_id": f.doc_b})).await;
        assert!(read_own.contains("tenancy deposits"), "own read: {read_own}");
        let read_corpus = call("read_document", serde_json::json!({"doc_id": f.doc_corpus})).await;
        assert!(read_corpus.contains("arbitration"), "corpus read: {read_corpus}");
    }

    #[tokio::test]
    async fn s3_ingest_is_admin_only() {
        let f = fixture().await;
        let client = reqwest::Client::new();
        let resp = client.post(format!("{}/api/v1/vault/ingest?bucket=attacker-bucket", f.base))
            .bearer_auth(&f.b_token).send().await.unwrap();
        assert_eq!(resp.status(), 403, "non-admin S3 ingest must be denied");
        let resp = client.post(format!("{}/api/v1/vault/ingest", f.base))
            .bearer_auth(&f.admin_token).send().await.unwrap();
        assert_ne!(resp.status(), 403, "admin must pass the gate (S3 unconfigured in tests)");
    }

    #[tokio::test]
    async fn space_move_attacker_denied() {
        let f = fixture().await;
        let client = reqwest::Client::new();
        let b_space = f.state.spaces.create("B team", &f.b.id, &f.b.email).unwrap();
        // C1: B moves the default matter (everyone's uploads) into B's Space.
        let resp = client.patch(format!("{}/api/v1/matters/{}", f.base, f.default_matter))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"space_id": b_space.id}))
            .send().await.unwrap();
        assert_ne!(resp.status(), 200, "attacker moved default matter into own Space");
        assert!(f.state.matters.get(&f.default_matter).unwrap().space_id.is_none());
        assert!(!doc_visible(&f.state, &f.b, &f.doc_a), "attacker inherited A's doc");
        // C1b: Space editor (not owner) moves a Space matter to own Space.
        let a_space = f.state.spaces.create("A team", &f.a.id, &f.a.email).unwrap();
        f.state.spaces.upsert_member(&a_space.id, &f.b.id, &f.b.email, "editor").unwrap();
        let shared = f.state.matters.create("Shared", "", "General", "", &f.a.email, Some(a_space.id.clone())).unwrap();
        f.state.matters.add_document(&shared.id, &f.doc_a).unwrap();
        let resp = client.patch(format!("{}/api/v1/matters/{}", f.base, shared.id))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"space_id": b_space.id}))
            .send().await.unwrap();
        assert_ne!(resp.status(), 200, "editor re-shared Space matter");
        assert_eq!(f.state.matters.get(&shared.id).unwrap().space_id.as_deref(), Some(a_space.id.as_str()));
        // Owner on both sides may move; own-docs spaceless matter may move.
        let a_space2 = f.state.spaces.create("A team 2", &f.a.id, &f.a.email).unwrap();
        let resp = client.patch(format!("{}/api/v1/matters/{}", f.base, shared.id))
            .bearer_auth(&f.a_token)
            .json(&serde_json::json!({"space_id": a_space2.id}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "space owner move");
        let own = f.state.matters.create("B own", "", "General", "", &f.b.email, None).unwrap();
        f.state.matters.add_document(&own.id, &f.doc_b).unwrap();
        let resp = client.patch(format!("{}/api/v1/matters/{}", f.base, own.id))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"space_id": b_space.id}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "own-docs spaceless move");
    }

    #[tokio::test]
    async fn timeline_and_list_activity_own_only_on_spaceless() {
        let f = fixture().await;
        f.state.activity.record(
            crate::activity::ActivityEvent::new(&f.a.id, &f.a.email, "upload", "a-secret.txt", "", "Zqxalpha excerpt", 0, 0)
                .with_matter(Some(f.default_matter.clone())),
        )
        .unwrap();
        f.state.activity.record(
            crate::activity::ActivityEvent::new(&f.b.id, &f.b.email, "query", "b question", "", "b excerpt", 0, 0)
                .with_matter(Some(f.default_matter.clone())),
        )
        .unwrap();
        let client = reqwest::Client::new();
        let body = client.get(format!("{}/api/v1/matters/{}/timeline", f.base, f.default_matter))
            .bearer_auth(&f.b_token).send().await.unwrap().text().await.unwrap();
        assert!(!body.contains("a-secret") && !body.contains("Zqxalpha") && !body.contains(&f.a.email), "timeline leaked: {body}");
        assert!(body.contains("b question"), "own activity missing: {body}");
        let list: serde_json::Value = client.get(format!("{}/api/v1/matters", f.base))
            .bearer_auth(&f.b_token).send().await.unwrap().json().await.unwrap();
        let def = list.as_array().unwrap().iter().find(|m| m["id"] == f.default_matter).unwrap();
        assert_eq!(def["activity_count"], 1, "activity_count leaked others: {def}");
        let ids = def["document_ids"].as_array().unwrap();
        assert!(!ids.iter().any(|i| i == &f.doc_a), "list leaked doc ids: {def}");
        let mem: serde_json::Value = client.get(format!("{}/api/v1/matters/{}/memory", f.base, f.default_matter))
            .bearer_auth(&f.b_token).send().await.unwrap().json().await.unwrap();
        assert_eq!(mem["activity_count"], 1, "memory activity_count leaked: {mem}");
    }

    #[tokio::test]
    async fn viewer_cannot_reshare_via_attach() {
        let f = fixture().await;
        let a_space = f.state.spaces.create("A team", &f.a.id, &f.a.email).unwrap();
        f.state.spaces.upsert_member(&a_space.id, &f.b.id, &f.b.email, "viewer").unwrap();
        let shared = f.state.matters.create("Shared", "", "General", "", &f.a.email, Some(a_space.id)).unwrap();
        f.state.matters.add_document(&shared.id, &f.doc_a).unwrap();
        let b_space = f.state.spaces.create("B team", &f.b.id, &f.b.email).unwrap();
        let b_matter = f.state.matters.create("B matter", "", "General", "", &f.b.email, Some(b_space.id)).unwrap();
        let client = reqwest::Client::new();
        // C3: viewer attaches A's doc into B's Space matter.
        let resp = client.post(format!("{}/api/v1/matters/{}/documents", f.base, b_matter.id))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"doc_id": f.doc_a}))
            .send().await.unwrap();
        assert_ne!(resp.status(), 200, "viewer re-shared A's doc");
        assert!(!f.state.matters.get(&b_matter.id).unwrap().document_ids.contains(&f.doc_a));
        // Owner attaching own doc into own Space matter still works,
        // and the response carries only visible ids.
        let resp = client.post(format!("{}/api/v1/matters/{}/documents", f.base, b_matter.id))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"doc_id": f.doc_b}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "owner attach own doc");
    }

    #[tokio::test]
    async fn spaceless_rename_delete_restricted() {
        let f = fixture().await;
        let a_matter = f.state.matters.create("A brief", "", "General", "", &f.a.email, None).unwrap();
        f.state.matters.add_document(&a_matter.id, &f.doc_a).unwrap();
        let client = reqwest::Client::new();
        let resp = client.patch(format!("{}/api/v1/matters/{}", f.base, a_matter.id))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"title": "hijacked"}))
            .send().await.unwrap();
        assert_ne!(resp.status(), 200, "B renamed A's spaceless matter");
        let resp = client.delete(format!("{}/api/v1/matters/{}", f.base, a_matter.id))
            .bearer_auth(&f.b_token).send().await.unwrap();
        assert_ne!(resp.status(), 200, "B deleted A's spaceless matter");
        assert!(f.state.matters.get(&a_matter.id).is_some());
        // Creator deleting own empty spaceless matter still works.
        let own = f.state.matters.create("B empty", "", "General", "", &f.b.email, None).unwrap();
        let resp = client.delete(format!("{}/api/v1/matters/{}", f.base, own.id))
            .bearer_auth(&f.b_token).send().await.unwrap();
        assert_eq!(resp.status(), 200, "creator deletes own empty matter");
    }

    #[tokio::test]
    async fn dedup_upload_cannot_reshare_or_overwrite() {
        let f = fixture().await;
        let client = reqwest::Client::new();
        // A's retained original; B's identical re-upload must not replace it.
        crate::originals::save_original(&f.doc_a, "a-secret.txt", Some("txt"), b"orig").unwrap();
        let b_space = f.state.spaces.create("B team", &f.b.id, &f.b.email).unwrap();
        let b_matter = f.state.matters.create("B matter", "", "General", "", &f.b.email, Some(b_space.id)).unwrap();
        let upload = |token: String, matter_id: Option<String>| {
            let client = client.clone();
            let base = f.base.clone();
            async move {
                let body = client.post(format!("{base}/api/v1/vault/documents"))
                    .bearer_auth(token)
                    .json(&serde_json::json!({
                        "title": "B copy", "file_name": "b-copy.txt",
                        "text": "Zqxalpha confidential merger terms for Alpha Holdings.",
                        "matter_id": matter_id, "jurisdiction": "MH",
                    }))
                    .send().await.unwrap().text().await.unwrap();
                serde_json::from_str::<serde_json::Value>(body.trim()).unwrap()
            }
        };
        // Byte-identical re-upload into B's Space matter: denied, not filed.
        let resp = upload(f.b_token.clone(), Some(b_matter.id.clone())).await;
        assert!(resp.get("error").is_some(), "dedup upload into own Space must fail: {resp}");
        assert!(!f.state.matters.get(&b_matter.id).unwrap().document_ids.contains(&f.doc_a));
        assert!(!doc_visible(&f.state, &f.b, &f.doc_a), "B inherited A's doc via dedup");
        assert_ne!(f.state.rag.doc_info(&f.doc_a).unwrap().meta.jurisdiction.as_deref(), Some("MH"),
            "B merged metadata onto A's doc");
        let (_, name, _) = crate::originals::resolve_original_in(&crate::originals::originals_dir(), &f.doc_a).unwrap();
        assert_eq!(name, "a-secret.txt", "B overwrote A's retained original");
        // Into B's own spaceless matter / default: no-op success, no filing,
        // no doc_id handed back for a document B cannot see.
        let b_own = f.state.matters.create("B own", "", "General", "", &f.b.email, None).unwrap();
        let resp = upload(f.b_token.clone(), Some(b_own.id.clone())).await;
        assert!(resp.get("error").is_none(), "spaceless dedup should not error: {resp}");
        assert!(resp.get("doc_id").is_none(), "invisible dedup doc_id leaked: {resp}");
        assert!(!f.state.matters.get(&b_own.id).unwrap().document_ids.contains(&f.doc_a));
        let resp = upload(f.b_token.clone(), None).await;
        assert!(resp.get("error").is_none() && resp.get("doc_id").is_none(), "default dedup: {resp}");
        // Owner re-upload into own Space matter still works and files.
        let a_space = f.state.spaces.create("A team", &f.a.id, &f.a.email).unwrap();
        let a_matter = f.state.matters.create("A matter", "", "General", "", &f.a.email, Some(a_space.id)).unwrap();
        let resp = upload(f.a_token.clone(), Some(a_matter.id.clone())).await;
        assert_eq!(resp["doc_id"], f.doc_a, "owner re-upload: {resp}");
        assert!(f.state.matters.get(&a_matter.id).unwrap().document_ids.contains(&f.doc_a));
    }

    #[tokio::test]
    async fn deleted_space_matters_tombstoned_not_spaceless() {
        let f = fixture().await;
        let client = reqwest::Client::new();
        let space = f.state.spaces.create("A team", &f.a.id, &f.a.email).unwrap();
        f.state.spaces.upsert_member(&space.id, &f.b.id, &f.b.email, "editor").unwrap();
        let matter = f.state.matters.create("SecretDeal", "SecretClient", "General", "secret notes", &f.a.email, Some(space.id.clone())).unwrap();
        f.state.matters.add_document(&matter.id, &f.doc_a).unwrap();
        let resp = client.delete(format!("{}/api/v1/spaces/{}", f.base, space.id))
            .bearer_auth(&f.a_token).send().await.unwrap();
        assert_eq!(resp.status(), 200, "space owner deletes space");
        // Former member: matter metadata must not downgrade to spaceless-open.
        let list = client.get(format!("{}/api/v1/matters", f.base))
            .bearer_auth(&f.b_token).send().await.unwrap().text().await.unwrap();
        assert!(!list.contains("SecretDeal") && !list.contains("SecretClient") && !list.contains("secret notes"),
            "tombstoned matter leaked in list: {list}");
        let resp = client.get(format!("{}/api/v1/matters/{}", f.base, matter.id))
            .bearer_auth(&f.b_token).send().await.unwrap();
        assert_eq!(resp.status(), 404, "former member reads tombstoned matter");
        assert!(!doc_visible(&f.state, &f.b, &f.doc_a), "former member kept doc access");
        // Creator still sees it and can reassign it to a new Space; admin sees it.
        let list = client.get(format!("{}/api/v1/matters", f.base))
            .bearer_auth(&f.admin_token).send().await.unwrap().text().await.unwrap();
        assert!(list.contains("SecretDeal"), "admin cannot see tombstoned matter: {list}");
        let resp = client.get(format!("{}/api/v1/matters/{}", f.base, matter.id))
            .bearer_auth(&f.a_token).send().await.unwrap();
        assert_eq!(resp.status(), 200, "creator reads own tombstoned matter");
        let new_space = f.state.spaces.create("A team 2", &f.a.id, &f.a.email).unwrap();
        let resp = client.patch(format!("{}/api/v1/matters/{}", f.base, matter.id))
            .bearer_auth(&f.a_token)
            .json(&serde_json::json!({"space_id": new_space.id}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "creator reassigns tombstoned matter");
        assert_eq!(f.state.matters.get(&matter.id).unwrap().space_id.as_deref(), Some(new_space.id.as_str()));
    }

    #[tokio::test]
    async fn tombstoned_recovery_creator_only_without_others_content() {
        let f = fixture().await;
        let client = reqwest::Client::new();
        let (c, _c_tokens) = f.state.auth.register("c@access.test", "access-test-password").unwrap();
        // A's matter in a Space, holding B's document; Space deleted.
        let space = f.state.spaces.create("A team", &f.a.id, &f.a.email).unwrap();
        let matter = f.state.matters.create("MixedDeal", "", "General", "", &f.a.email, Some(space.id.clone())).unwrap();
        f.state.matters.add_document(&matter.id, &f.doc_b).unwrap();
        let resp = client.delete(format!("{}/api/v1/spaces/{}", f.base, space.id))
            .bearer_auth(&f.a_token).send().await.unwrap();
        assert_eq!(resp.status(), 200, "space owner deletes space");
        assert!(f.state.matters.get(&matter.id).unwrap().is_tombstoned());
        // Creator reassigning to a Space they edit (C a member) would
        // re-share B's doc to C; spaceless would expose its metadata.
        // Both denied while it holds B's content; admin-only.
        let new_space = f.state.spaces.create("A team 2", &f.a.id, &f.a.email).unwrap();
        f.state.spaces.upsert_member(&new_space.id, &c.id, &c.email, "viewer").unwrap();
        for target in [new_space.id.clone(), String::new()] {
            let resp = client.patch(format!("{}/api/v1/matters/{}", f.base, matter.id))
                .bearer_auth(&f.a_token)
                .json(&serde_json::json!({"space_id": target}))
                .send().await.unwrap();
            assert_ne!(resp.status(), 200, "creator recovered tombstoned matter holding B's doc to {target:?}");
            assert!(f.state.matters.get(&matter.id).unwrap().is_tombstoned(), "matter left tombstone");
        }
        assert!(!doc_visible(&f.state, &c, &f.doc_b), "B's doc re-shared to new Space member");
        // Admin may still recover it.
        let resp = client.patch(format!("{}/api/v1/matters/{}", f.base, matter.id))
            .bearer_auth(&f.admin_token)
            .json(&serde_json::json!({"space_id": new_space.id}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "admin recovers tombstoned matter holding others' content");
        // Creator with only their own documents still recovers.
        let space2 = f.state.spaces.create("A solo", &f.a.id, &f.a.email).unwrap();
        let own = f.state.matters.create("OwnDeal", "", "General", "", &f.a.email, Some(space2.id.clone())).unwrap();
        f.state.matters.add_document(&own.id, &f.doc_a).unwrap();
        let resp = client.delete(format!("{}/api/v1/spaces/{}", f.base, space2.id))
            .bearer_auth(&f.a_token).send().await.unwrap();
        assert_eq!(resp.status(), 200, "space owner deletes second space");
        let resp = client.patch(format!("{}/api/v1/matters/{}", f.base, own.id))
            .bearer_auth(&f.a_token)
            .json(&serde_json::json!({"space_id": new_space.id}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "creator recovers own-docs tombstoned matter");
        assert_eq!(f.state.matters.get(&own.id).unwrap().space_id.as_deref(), Some(new_space.id.as_str()));
    }

    #[tokio::test]
    async fn spaceless_attach_detach_creator_only() {
        let f = fixture().await;
        let client = reqwest::Client::new();
        let a_matter = f.state.matters.create("A brief", "", "General", "", &f.a.email, None).unwrap();
        f.state.matters.add_document(&a_matter.id, &f.doc_a).unwrap();
        f.state.matters.add_document(&a_matter.id, &f.doc_corpus).unwrap();
        f.state.matters.add_document(&a_matter.id, &f.doc_b).unwrap();
        // B attaches own doc to A's spaceless matter (locks A out): denied.
        let b_own = f.state.matters.create("B brief", "", "General", "", &f.b.email, None).unwrap();
        let resp = client.post(format!("{}/api/v1/matters/{}/documents", f.base, a_matter.id))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"doc_id": f.doc_b}))
            .send().await.unwrap();
        assert_ne!(resp.status(), 200, "B attached into A's spaceless matter");
        // B detaches others' (visible corpus) and even own doc from A's matter: denied.
        for doc in [&f.doc_corpus, &f.doc_b] {
            let resp = client.delete(format!("{}/api/v1/matters/{}/documents/{}", f.base, a_matter.id, doc))
                .bearer_auth(&f.b_token).send().await.unwrap();
            assert_ne!(resp.status(), 200, "B detached {doc} from A's spaceless matter");
            assert!(f.state.matters.get(&a_matter.id).unwrap().document_ids.contains(doc));
        }
        // Creator attach/detach on own spaceless matter works; B on own works.
        let resp = client.delete(format!("{}/api/v1/matters/{}/documents/{}", f.base, a_matter.id, f.doc_corpus))
            .bearer_auth(&f.a_token).send().await.unwrap();
        assert_eq!(resp.status(), 200, "creator detaches from own matter");
        let resp = client.post(format!("{}/api/v1/matters/{}/documents", f.base, b_own.id))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"doc_id": f.doc_b}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "creator attaches to own matter");
        let resp = client.delete(format!("{}/api/v1/matters/{}/documents/{}", f.base, b_own.id, f.doc_b))
            .bearer_auth(&f.b_token).send().await.unwrap();
        assert_eq!(resp.status(), 200, "creator detaches from own matter");
        // Default matter: owner may attach own doc; nobody detaches others'.
        let resp = client.post(format!("{}/api/v1/matters/{}/documents", f.base, f.default_matter))
            .bearer_auth(&f.b_token)
            .json(&serde_json::json!({"doc_id": f.doc_b}))
            .send().await.unwrap();
        assert_eq!(resp.status(), 200, "owner attaches own doc to default");
        let resp = client.delete(format!("{}/api/v1/matters/{}/documents/{}", f.base, f.default_matter, f.doc_corpus))
            .bearer_auth(&f.b_token).send().await.unwrap();
        assert_ne!(resp.status(), 200, "B detached corpus from default");
    }
}
