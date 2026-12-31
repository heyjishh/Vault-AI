//! Spaces — multi-tenant containers above Briefs.
//!
//! A Space has an owner and members with roles (`owner` / `editor` /
//! `viewer`). A Brief filed in a Space is visible only to that Space's
//! members: listing, detail, scoped Ask retrieval, Draft grounding and
//! Vault filing all enforce membership. Briefs with no Space keep the
//! legacy behaviour (visible to every authenticated user), so existing
//! deployments are unaffected until they adopt Spaces.
//!
//! Roles: viewer = read + scoped queries; editor = viewer + upload /
//! edit briefs; owner = editor + manage members + delete the space.
//! Platform admins can see/rename Spaces but cannot manage
//! membership or reach case data without being members.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const ROLE_OWNER: &str = "owner";
pub const ROLE_EDITOR: &str = "editor";
pub const ROLE_VIEWER: &str = "viewer";

pub fn valid_role(role: &str) -> bool {
    matches!(role, ROLE_OWNER | ROLE_EDITOR | ROLE_VIEWER)
}

/// Can this role change content (upload, edit briefs)?
pub fn role_can_edit(role: &str) -> bool {
    matches!(role, ROLE_OWNER | ROLE_EDITOR)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceMember {
    pub user_id: String,
    pub email: String,
    pub role: String,
    /// Explicit fee access (Phase 3): an editor sees fees only when
    /// the Space owner granted this. The owner has fee access by
    /// default and needs no flag. Rides the members JSON (file +
    /// Postgres `members` JSONB), so no new table/column.
    #[serde(default)]
    pub fee_access: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Space {
    pub id: String,
    pub name: String,
    pub owner_id: String,
    #[serde(default)]
    pub members: Vec<SpaceMember>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Space {
    /// The member's role in this space, if a member at all.
    pub fn role_of(&self, user_id: &str) -> Option<&str> {
        self.members
            .iter()
            .find(|m| m.user_id == user_id)
            .map(|m| m.role.as_str())
    }
}

pub struct SpaceStore {
    spaces: RwLock<Vec<Space>>,
    path: PathBuf,
    /// Postgres writer (RDS). Attached by main.rs; when present,
    /// mutations are targeted single-row critical writes (acked).
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

impl SpaceStore {
    pub fn load(path: PathBuf) -> Self {
        let spaces: Vec<Space> = crate::json_store::load(&path);
        Self {
            spaces: RwLock::new(spaces),
            path,
            db: std::sync::OnceLock::new(),
        }
    }

    /// Empty store (no file backing); used with [`Self::restore`]
    /// when the state comes from Postgres.
    pub fn new() -> Self {
        Self {
            spaces: RwLock::new(Vec::new()),
            path: PathBuf::new(),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Replace the in-memory state with rows loaded from Postgres.
    pub fn restore(&self, spaces: Vec<Space>) {
        *self.spaces.write().unwrap() = spaces;
    }

    /// Attach the Postgres writer; after this, `save()` writes
    /// through to Postgres and stops touching the JSON file.
    pub fn attach_db(&self, handle: crate::db::DbWriterHandle) {
        let _ = self.db.set(handle);
    }

    /// Critical commit: persist-then-apply with Postgres (acked);
    /// JSON fallback saves the would-be state, then applies.
    fn commit(
        &self,
        write: crate::db::DbWrite,
        spaces: &mut Vec<Space>,
        apply: impl FnOnce(&mut Vec<Space>),
    ) -> Result<(), String> {
        if let Some(h) = self.db.get() {
            h.write_critical_sync(write)?;
            apply(spaces);
            Ok(())
        } else {
            // JSON persist-then-apply (I10): save the would-be
            // state first; a failed save leaves memory untouched.
            let mut next = spaces.clone();
            apply(&mut next);
            self.save_json(&next)?;
            *spaces = next;
            Ok(())
        }
    }

    fn save_json(&self, spaces: &[Space]) -> Result<(), String> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec(spaces).map_err(|e| e.to_string())?;        crate::json_store::write(&self.path, &bytes, false)
    }

    pub fn create(
        &self,
        name: &str,
        owner_id: &str,
        owner_email: &str,
    ) -> Result<Space, String> {
        let now = Utc::now();
        let space = Space {
            id: legal_rag_common::new_id(),
            name: name.to_string(),
            owner_id: owner_id.to_string(),
            members: vec![SpaceMember {
                user_id: owner_id.to_string(),
                email: owner_email.to_string(),
                role: ROLE_OWNER.to_string(),
                fee_access: false,
            }],
            created_at: now,
            updated_at: now,
        };
        let mut spaces = self.spaces.write().unwrap();
        let write = crate::db_sql::upsert_space(&space);
        let out = space.clone();
        self.commit(write, &mut spaces, move |ss| ss.push(space))?;
        Ok(out)
    }

    pub fn get(&self, id: &str) -> Option<Space> {
        self.spaces
            .read()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .cloned()
    }

    /// Every space the user belongs to.
    pub fn for_user(&self, user_id: &str) -> Vec<Space> {
        let mut out: Vec<Space> = self
            .spaces
            .read()
            .unwrap()
            .iter()
            .filter(|s| s.role_of(user_id).is_some())
            .cloned()
            .collect();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        out
    }

    pub fn list_all(&self) -> Vec<Space> {
        self.spaces.read().unwrap().clone()
    }

    fn replace(&self, spaces: &mut Vec<Space>, space: Space) -> Result<Space, String> {
        let write = crate::db_sql::upsert_space(&space);
        let out = space.clone();
        self.commit(write, spaces, move |ss| {
            if let Some(slot) = ss.iter_mut().find(|s| s.id == space.id) {
                *slot = space;
            }
        })?;
        Ok(out)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Option<Space>, String> {
        let mut spaces = self.spaces.write().unwrap();
        let Some(mut space) = spaces.iter().find(|s| s.id == id).cloned() else {
            return Ok(None);
        };
        space.name = name.to_string();
        space.updated_at = Utc::now();
        Ok(Some(self.replace(&mut spaces, space)?))
    }

    pub fn delete(&self, id: &str) -> Result<bool, String> {
        let mut spaces = self.spaces.write().unwrap();
        if !spaces.iter().any(|s| s.id == id) {
            return Ok(false);
        }
        let write = crate::db_sql::delete_space(id);
        let id = id.to_string();
        self.commit(write, &mut spaces, move |ss| ss.retain(|s| s.id != id))?;
        Ok(true)
    }

    /// Add a member or change their role. The space owner can never be
    /// demoted or displaced through this path.
    pub fn upsert_member(
        &self,
        id: &str,
        user_id: &str,
        email: &str,
        role: &str,
    ) -> Result<Option<Space>, String> {
        let mut spaces = self.spaces.write().unwrap();
        let Some(mut space) = spaces.iter().find(|s| s.id == id).cloned() else {
            return Ok(None);
        };
        if space.owner_id == user_id && role != ROLE_OWNER {
            return Ok(Some(space)); // owner keeps the owner role
        }
        if let Some(m) = space.members.iter_mut().find(|m| m.user_id == user_id) {
            m.role = role.to_string();
            m.email = email.to_string();
            // Demotion to viewer clears any fee grant: re-promotion
            // must not silently restore fee access.
            if role == ROLE_VIEWER {
                m.fee_access = false;
            }
        } else {
            space.members.push(SpaceMember {
                user_id: user_id.to_string(),
                email: email.to_string(),
                role: role.to_string(),
                fee_access: false,
            });
        }
        space.updated_at = Utc::now();
        Ok(Some(self.replace(&mut spaces, space)?))
    }

    /// Remove a member. The owner cannot be removed.
    pub fn remove_member(
        &self,
        id: &str,
        user_id: &str,
    ) -> Result<Option<Space>, String> {
        let mut spaces = self.spaces.write().unwrap();
        let Some(mut space) = spaces.iter().find(|s| s.id == id).cloned() else {
            return Ok(None);
        };
        if space.owner_id == user_id {
            return Ok(None);
        }
        space.members.retain(|m| m.user_id != user_id);
        space.updated_at = Utc::now();
        Ok(Some(self.replace(&mut spaces, space)?))
    }

    /// Grant or revoke a member's fee access. Owner-only is
    /// enforced in routes; here: only editors can hold a grant
    /// (the owner has fee access by default, a viewer never), and
    /// a non-member is `Ok(None)`. Revoking is always allowed.
    pub fn set_fee_access(
        &self,
        id: &str,
        user_id: &str,
        granted: bool,
    ) -> Result<Option<Space>, String> {
        let mut spaces = self.spaces.write().unwrap();
        let Some(mut space) = spaces.iter().find(|s| s.id == id).cloned() else {
            return Ok(None);
        };
        let Some(member) = space.members.iter_mut().find(|m| m.user_id == user_id) else {
            return Ok(None);
        };
        if granted && member.role != ROLE_EDITOR {
            return Err(
                "fee access can be granted only to an editor — the Space owner                  already has it and viewers are read-only"
                    .to_string(),
            );
        }
        member.fee_access = granted;
        space.updated_at = Utc::now();
        Ok(Some(self.replace(&mut spaces, space)?))
    }

    /// Map of space id → the user's role, for every space they belong to.
    pub fn roles_for(&self, user_id: &str) -> HashMap<String, String> {
        self.spaces
            .read()
            .unwrap()
            .iter()
            .filter_map(|s| s.role_of(user_id).map(|r| (s.id.clone(), r.to_string())))
            .collect()
    }
}

/// Access decision for one Brief, given the caller's space roles.
/// `is_admin` (platform admin) bypasses membership entirely.
pub fn can_read(space_id: Option<&str>, roles: &HashMap<String, String>, is_admin: bool) -> bool {
    match space_id {
        None => true, // legacy brief: no space boundary
        Some(sid) => is_admin || roles.contains_key(sid),
    }
}

/// Edit decision for one Brief: editor+ in its space (or legacy rules:
/// any authenticated user, as before Spaces existed).
pub fn can_edit(space_id: Option<&str>, roles: &HashMap<String, String>, is_admin: bool) -> bool {
    match space_id {
        None => true,
        Some(sid) => {
            is_admin || roles.get(sid).map(|r| role_can_edit(r)).unwrap_or(false)
        }
    }
}

/// Why case data was denied. Routes map these: `NoSpace` and
/// `ReadOnly` are a plain 403 (the caller may see the matter itself),
/// `NotMember` is a 404 so a private case's existence stays hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseAccessError {
    /// Legacy matter with no Space: case features stay locked until
    /// it is assigned one — never the visible-to-everyone legacy rule.
    NoSpace,
    /// Not a member of the matter's Space (or the Space is gone).
    NotMember,
    /// Member, but viewer: reads case data, cannot write it.
    ReadOnly,
    /// Member, but fees are owner / granted-editor only (Phase 3):
    /// viewer and ungranted editor alike, read and write.
    FeeAccessDenied,
}

/// Read gate for case data: the caller's Space role, or why not.
/// Unlike [`can_read`], a spaceless matter denies everyone and there
/// is no admin bypass — case data (parties, fees, clients) is never
/// world-visible. Every case endpoint goes through this (or
/// [`case_write_access`]).
pub fn case_access(
    spaces: &SpaceStore,
    matter: &crate::matters::Matter,
    user_id: &str,
) -> Result<String, CaseAccessError> {
    let sid = matter
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(CaseAccessError::NoSpace)?;
    let space = spaces.get(sid).ok_or(CaseAccessError::NotMember)?;
    match space.role_of(user_id) {
        Some(role) if valid_role(role) => Ok(role.to_string()),
        _ => Err(CaseAccessError::NotMember),
    }
}

/// Write gate for case data: editor/owner only, viewer is read-only.
pub fn case_write_access(
    spaces: &SpaceStore,
    matter: &crate::matters::Matter,
    user_id: &str,
) -> Result<String, CaseAccessError> {
    let role = case_access(spaces, matter, user_id)?;
    if role_can_edit(&role) {
        Ok(role)
    } else {
        Err(CaseAccessError::ReadOnly)
    }
}

/// Fee gate (Phase 3 Task 12): the Space owner, or an editor the
/// owner explicitly granted fee access. Stricter than
/// [`case_access`]/[`case_write_access`] — a viewer or ungranted
/// editor is denied read AND write, and there is no admin bypass.
/// Returns the caller's role.
pub fn fee_access(
    spaces: &SpaceStore,
    matter: &crate::matters::Matter,
    user_id: &str,
) -> Result<String, CaseAccessError> {
    let sid = matter
        .space_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(CaseAccessError::NoSpace)?;
    fee_access_space(spaces, sid, user_id)
}

/// The same fee gate by Space alone (Task 13 outstanding view:
/// invoices are filtered to Spaces the caller has fee access in).
pub fn fee_access_space(
    spaces: &SpaceStore,
    space_id: &str,
    user_id: &str,
) -> Result<String, CaseAccessError> {
    let space = spaces.get(space_id).ok_or(CaseAccessError::NotMember)?;
    let member = space
        .members
        .iter()
        .find(|m| m.user_id == user_id && valid_role(&m.role))
        .ok_or(CaseAccessError::NotMember)?;
    if member.role == ROLE_OWNER || (member.role == ROLE_EDITOR && member.fee_access) {
        Ok(member.role.clone())
    } else {
        Err(CaseAccessError::FeeAccessDenied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matters::Matter;

    fn matter(space_id: Option<String>) -> Matter {
        Matter {
            id: "m-1".to_string(),
            title: "Case".to_string(),
            client: String::new(),
            kind: String::new(),
            status: "Active".to_string(),
            notes: String::new(),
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
            created_by: "owner-1".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// Store with one space: owner-1 owns, editor-1 edits, viewer-1 views.
    fn store_with_space() -> (SpaceStore, String) {
        let spaces = SpaceStore::new();
        let space = spaces.create("Firm", "owner-1", "owner@example.com").unwrap();
        spaces.upsert_member(&space.id, "editor-1", "editor@example.com", ROLE_EDITOR).unwrap();
        spaces.upsert_member(&space.id, "viewer-1", "viewer@example.com", ROLE_VIEWER).unwrap();
        (spaces, space.id)
    }

    #[test]
    fn legacy_matter_without_space_denied() {
        let (spaces, _sid) = store_with_space();
        // Even the space owner gets no case access on a spaceless matter:
        // case data must never ride the legacy visible-to-everyone rule.
        assert_eq!(
            case_access(&spaces, &matter(None), "owner-1"),
            Err(CaseAccessError::NoSpace)
        );
        assert_eq!(
            case_write_access(&spaces, &matter(None), "owner-1"),
            Err(CaseAccessError::NoSpace)
        );
        // An empty space id is no space, not a lookup that might match.
        assert_eq!(
            case_access(&spaces, &matter(Some("  ".to_string())), "owner-1"),
            Err(CaseAccessError::NoSpace)
        );
    }

    #[test]
    fn viewer_cannot_write_case() {
        let (spaces, sid) = store_with_space();
        let m = matter(Some(sid));
        assert_eq!(case_access(&spaces, &m, "viewer-1").unwrap(), ROLE_VIEWER);
        assert_eq!(
            case_write_access(&spaces, &m, "viewer-1"),
            Err(CaseAccessError::ReadOnly)
        );
    }

    #[test]
    fn editor_can_write_case() {
        let (spaces, sid) = store_with_space();
        let m = matter(Some(sid));
        assert_eq!(case_write_access(&spaces, &m, "editor-1").unwrap(), ROLE_EDITOR);
        assert_eq!(case_write_access(&spaces, &m, "owner-1").unwrap(), ROLE_OWNER);
    }

    #[test]
    fn non_member_denied_case() {
        let (spaces, sid) = store_with_space();
        assert_eq!(
            case_access(&spaces, &matter(Some(sid)), "outsider-1"),
            Err(CaseAccessError::NotMember)
        );
        // A dangling space id (space deleted) denies the same way.
        assert_eq!(
            case_access(&spaces, &matter(Some("gone".to_string())), "owner-1"),
            Err(CaseAccessError::NotMember)
        );
    }

    /// One edit = one targeted row write on the critical lane.
    #[test]
    fn single_edit_writes_one_row() {
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(4, 4);
        let store = std::sync::Arc::new(SpaceStore::new());
        store.attach_db(handle);
        let s2 = store.clone();
        let t = std::thread::spawn(move || s2.create("Team", "u1", "u@x"));
        let job = rx.critical.blocking_recv().expect("critical job");
        let crate::db::CriticalJob::Write { write, ack } = job else {
            panic!("expected write job");
        };
        match &write {
            crate::db::DbWrite::Sql { sql, .. } => {
                assert!(sql.contains("INSERT INTO spaces"), "{sql}");
                assert!(!sql.contains("DELETE"), "no whole-table replace: {sql}");
            }
            other => panic!("expected single-row sql, got {other:?}"),
        }
        assert!(rx.critical.try_recv().is_err(), "exactly one write");
        let _ = ack.send(Ok(()));
        t.join().unwrap().unwrap();
        assert_eq!(store.list_all().len(), 1);
    }

    #[test]
    fn json_save_failure_leaves_memory_untouched() {
        let path = std::env::temp_dir().join("no-such-dir-b1b/spaces.json");
        let store = SpaceStore::load(path);
        assert!(store.create("Team", "u1", "u@x").is_err());
        assert!(store.list_all().is_empty(), "failed JSON save must not apply in memory");
    }

    /// Phase 3 Task 12: fees need the owner, or an editor the owner
    /// explicitly granted fee access. Viewer and ungranted editor
    /// are denied (member denial, not 404); demotion to viewer
    /// clears the grant.
    #[test]
    fn fee_access_owner_or_granted_editor_only() {
        let (spaces, sid) = store_with_space();
        let m = matter(Some(sid.clone()));
        assert_eq!(fee_access(&spaces, &m, "owner-1").unwrap(), ROLE_OWNER);
        assert_eq!(
            fee_access(&spaces, &m, "editor-1"),
            Err(CaseAccessError::FeeAccessDenied)
        );
        assert_eq!(
            fee_access(&spaces, &m, "viewer-1"),
            Err(CaseAccessError::FeeAccessDenied)
        );
        assert_eq!(
            fee_access(&spaces, &m, "outsider-1"),
            Err(CaseAccessError::NotMember)
        );
        assert_eq!(
            fee_access(&spaces, &matter(None), "owner-1"),
            Err(CaseAccessError::NoSpace)
        );

        // Grant -> editor passes; revoke -> denied again.
        spaces.set_fee_access(&sid, "editor-1", true).unwrap().unwrap();
        assert_eq!(fee_access(&spaces, &m, "editor-1").unwrap(), ROLE_EDITOR);
        spaces.set_fee_access(&sid, "editor-1", false).unwrap().unwrap();
        assert_eq!(
            fee_access(&spaces, &m, "editor-1"),
            Err(CaseAccessError::FeeAccessDenied)
        );

        // Granting a viewer is refused; granting a non-member is None.
        assert!(spaces.set_fee_access(&sid, "viewer-1", true).is_err());
        assert!(spaces.set_fee_access(&sid, "outsider-1", true).unwrap().is_none());

        // Demoting a granted editor to viewer clears the grant, so
        // re-promotion does not silently restore fee access.
        spaces.set_fee_access(&sid, "editor-1", true).unwrap().unwrap();
        spaces.upsert_member(&sid, "editor-1", "editor@example.com", ROLE_VIEWER).unwrap();
        spaces.upsert_member(&sid, "editor-1", "editor@example.com", ROLE_EDITOR).unwrap();
        assert_eq!(
            fee_access(&spaces, &m, "editor-1"),
            Err(CaseAccessError::FeeAccessDenied)
        );
    }
}

