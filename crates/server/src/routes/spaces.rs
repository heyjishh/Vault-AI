//! `/api/v1/spaces/*` — multi-tenant Spaces: CRUD + membership.
//!
//! A Space is a container above Briefs with an owner and members
//! (owner / editor / viewer). Briefs filed in a Space are visible only
//! to its members; enforcement lives in the matters/knowledge/vault
//! routes — this module manages the spaces themselves.

use axum::extract::{Path, State};
use axum::Json;
use legal_rag_auth::AuthUser;
use serde::Deserialize;

use crate::error::ApiError;
use crate::spaces::{Space, ROLE_EDITOR, ROLE_OWNER, ROLE_VIEWER};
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

/// Fetch a space the caller may at least see (member or admin); denial
/// is a 404 so private spaces do not leak their existence.
fn visible_space(state: &AppState, user: &legal_rag_auth::User, id: &str) -> Result<Space, ApiError> {
    let space = state.spaces.get(id).ok_or_else(|| not_found("space not found"))?;
    if is_admin(user) || space.role_of(&user.id).is_some() {
        Ok(space)
    } else {
        Err(not_found("space not found"))
    }
}

/// Only the space owner (or a platform admin) manages settings.
/// Membership is stricter — see `owner_space`.
fn ownable_space(state: &AppState, user: &legal_rag_auth::User, id: &str) -> Result<Space, ApiError> {
    let space = visible_space(state, user, id)?;
    if is_admin(user) || space.owner_id == user.id {
        Ok(space)
    } else {
        Err(forbidden("only the space owner can manage this space"))
    }
}

/// Membership changes are owner-only, with NO admin exception: a
/// platform admin who could add themselves as editor would gain
/// case access, voiding the no-admin-bypass rule for case data.
/// (Admins keep rename via `ownable_space`.) Denial for a visible
/// space is 403; a space the caller cannot see stays 404.
fn owner_space(state: &AppState, user: &legal_rag_auth::User, id: &str) -> Result<Space, ApiError> {
    let space = visible_space(state, user, id)?;
    if space.owner_id == user.id {
        Ok(space)
    } else {
        Err(forbidden("only the space owner can manage members"))
    }
}

/// Audit a membership change in Activity (kind `space`, protected
/// from user/purge deletion like case audit entries).
fn log_membership(
    state: &AppState,
    user: &legal_rag_auth::User,
    space_id: &str,
    title: &str,
    detail: String,
) {
    if let Err(e) = state.activity.record(
        crate::activity::ActivityEvent::new(
            &user.id, &user.email, "space", title, &detail, "", 0, 0,
        )
        .with_space(Some(space_id.to_string())),
    ) {
        tracing::error!(error = %e, "space membership audit record not persisted");
    }
}

/// List the spaces the caller belongs to (admins see all).
pub async fn list_spaces(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> Json<Vec<Space>> {
    if is_admin(&user) {
        Json(state.spaces.list_all())
    } else {
        Json(state.spaces.for_user(&user.id))
    }
}

#[derive(Deserialize)]
pub struct CreateSpaceRequest {
    pub name: String,
}

/// Create a space; the creator becomes its owner.
pub async fn create_space(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<CreateSpaceRequest>,
) -> Result<Json<Space>, ApiError> {
    if body.name.trim().is_empty() {
        return Err(legal_rag_common::Error::BadRequest("space name is empty".to_string()).into());
    }
    Ok(Json(
        state
            .spaces
            .create(body.name.trim(), &user.id, &user.email)
            .map_err(crate::error::storage)?,
    ))
}

/// One space with its members.
pub async fn get_space(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<Space>, ApiError> {
    Ok(Json(visible_space(&state, &user, &id)?))
}

#[derive(Deserialize)]
pub struct UpdateSpaceRequest {
    pub name: String,
}

/// Rename a space (owner/admin).
pub async fn update_space(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<UpdateSpaceRequest>,
) -> Result<Json<Space>, ApiError> {
    ownable_space(&state, &user, &id)?;
    if body.name.trim().is_empty() {
        return Err(legal_rag_common::Error::BadRequest("space name is empty".to_string()).into());
    }
    state
        .spaces
        .rename(&id, body.name.trim())
        .map_err(crate::error::storage)?
        .map(Json)
        .ok_or_else(|| not_found("space not found"))
}

/// Delete a space (owner/admin). Its briefs are NOT deleted — they
/// are tombstoned (`deleted:<space-id>`), readable only by their
/// creator or an admin until reassigned; they never downgrade to
/// spaceless-open briefs.
pub async fn delete_space(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    // Same lock as case creation: the case-data check below and a
    // concurrent first party/hearing/task cannot interleave.
    let _guard = state.cases.mutation_guard();
    ownable_space(&state, &user, &id)?;
    // Deleting the Space unfiles its briefs; a brief holding case
    // data must stay filed, so the Space cannot go while one does.
    if state.cases.has_clients_in_space(&id)
        || state.cases.has_invoices_in_space(&id)
        || state
            .matters
            .list()
            .iter()
            .any(|m| m.space_id.as_deref() == Some(id.as_str())
                && (m.has_case_fields() || state.cases.has_records(&m.id)))
    {
        return Err(forbidden(
            "this Space holds case data and cannot be deleted; delete the case Workspaces in it as their owner, or keep this Space",
        ));
    }
    state
        .matters
        .clear_space(&id)
        .map_err(crate::error::storage)?;
    state.spaces.delete(&id).map_err(crate::error::storage)?;
    Ok(Json(serde_json::json!({ "deleted": true })))
}

#[derive(Deserialize)]
pub struct AddMemberRequest {
    pub email: String,
    /// owner | editor | viewer (the space owner cannot be demoted).
    pub role: String,
}

/// Add a member by email, or change an existing member's role
/// (space owner only — no admin exception). The account must
/// already exist.
pub async fn add_member(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<AddMemberRequest>,
) -> Result<Json<Space>, ApiError> {
    // Same lock as case writes (I6): a role change cannot land
    // between a case write's membership check and its commit.
    let guard = state.cases.mutation_guard();
    let space = owner_space(&state, &user, &id)?;
    let role = body.role.trim().to_lowercase();
    if !crate::spaces::valid_role(&role) || role == ROLE_OWNER {
        return Err(legal_rag_common::Error::BadRequest(format!(
            "role must be {ROLE_EDITOR} or {ROLE_VIEWER}"
        ))
        .into());
    }
    let email = body.email.trim().to_lowercase();
    let target = state
        .auth
        .list_users()?
        .into_iter()
        .find(|u| u.email.to_lowercase() == email)
        .ok_or_else(|| not_found("no account with that email"))?;
    let updated = state
        .spaces
        .upsert_member(&id, &target.id, &target.email, &role)
        .map_err(crate::error::storage)?
        .ok_or_else(|| not_found("space not found"))?;
    drop(guard);
    if target.id != space.owner_id {
        let title = if space.members.iter().any(|m| m.user_id == target.id) {
            "Space member role changed"
        } else { "Space member added" };
        log_membership(&state, &user, &id, title,
            format!("{} as {role} in Space {}", target.email, space.name));
    }
    Ok(Json(updated))
}

/// Remove a member (space owner only; the owner cannot be removed).
pub async fn remove_member(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, user_id)): Path<(String, String)>,
) -> Result<Json<Space>, ApiError> {
    let guard = state.cases.mutation_guard();
    let space = owner_space(&state, &user, &id)?;
    if space.owner_id == user_id {
        return Err(legal_rag_common::Error::BadRequest(
            "the space owner cannot be removed".to_string(),
        )
        .into());
    }
    let removed_email = space.members.iter()
        .find(|m| m.user_id == user_id).map(|m| m.email.clone())
        .unwrap_or_else(|| user_id.clone());
    let updated = state
        .spaces
        .remove_member(&id, &user_id)
        .map_err(crate::error::storage)?
        .ok_or_else(|| not_found("space not found"))?;
    drop(guard);
    if space.members.iter().any(|m| m.user_id == user_id) {
        log_membership(&state, &user, &id, "Space member removed",
            format!("{removed_email} from Space {}", space.name));
    }
    Ok(Json(updated))
}

#[derive(Deserialize)]
pub struct FeeAccessRequest {
    pub granted: bool,
}

/// Grant or revoke an editor's fee access (Phase 3 Task 12).
/// Space owner only, no admin exception — same rule as membership,
/// since a grant is what unlocks fee data. Only editors can hold
/// a grant (the owner has fee access by default).
pub async fn set_member_fee_access(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path((id, user_id)): Path<(String, String)>,
    Json(body): Json<FeeAccessRequest>,
) -> Result<Json<Space>, ApiError> {
    // Same lock as fee writes: a revoke cannot land between a fee
    // write's grant check and its commit.
    let guard = state.cases.mutation_guard();
    let space = owner_space(&state, &user, &id)?;
    let member_email = space.members.iter()
        .find(|m| m.user_id == user_id).map(|m| m.email.clone());
    let updated = state
        .spaces
        .set_fee_access(&id, &user_id, body.granted)
        .map_err(|e| legal_rag_common::Error::BadRequest(e).into())
        .and_then(|o| o.ok_or_else(|| not_found("member not found")))?;
    drop(guard);
    if let Some(email) = member_email {
        log_membership(&state, &user, &id,
            if body.granted { "Fee access granted" } else { "Fee access revoked" },
            format!("{email} in Space {}", space.name));
    }
    Ok(Json(updated))
}
