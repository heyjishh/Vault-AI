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
    /// `save()` replaces the whole table in Postgres instead of
    /// writing the JSON file (the store is tiny).
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

impl SpaceStore {
    pub fn load(path: PathBuf) -> Self {
        let spaces: Vec<Space> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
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

    /// Whole-table replace (one transaction): DELETE + INSERTs.
    fn persist_all(&self) -> crate::db::DbWrite {
        let mut writes = vec![crate::db::DbWrite::sql("DELETE FROM spaces", vec![])];
        writes.extend(
            self.spaces
                .read()
                .unwrap()
                .iter()
                .map(crate::db_sql::upsert_space),
        );
        crate::db::DbWrite::Batch(writes)
    }

    fn save(&self) {
        if let Some(h) = self.db.get() {
            h.enqueue(self.persist_all());
            return;
        }
        if self.path.as_os_str().is_empty() {
            return;
        }
        if let Ok(spaces) = self.spaces.read() {
            if let Ok(bytes) = serde_json::to_vec(&*spaces) {
                let tmp = self.path.with_extension("json.tmp");
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(tmp, &self.path);
                }
            }
        }
    }

    pub fn create(&self, name: &str, owner_id: &str, owner_email: &str) -> Space {
        let now = Utc::now();
        let space = Space {
            id: legal_rag_common::new_id(),
            name: name.to_string(),
            owner_id: owner_id.to_string(),
            members: vec![SpaceMember {
                user_id: owner_id.to_string(),
                email: owner_email.to_string(),
                role: ROLE_OWNER.to_string(),
            }],
            created_at: now,
            updated_at: now,
        };
        self.spaces.write().unwrap().push(space.clone());
        self.save();
        space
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

    pub fn rename(&self, id: &str, name: &str) -> Option<Space> {
        let mut spaces = self.spaces.write().unwrap();
        let space = spaces.iter_mut().find(|s| s.id == id)?;
        space.name = name.to_string();
        space.updated_at = Utc::now();
        let out = space.clone();
        drop(spaces);
        self.save();
        Some(out)
    }

    pub fn delete(&self, id: &str) -> bool {
        let mut spaces = self.spaces.write().unwrap();
        let before = spaces.len();
        spaces.retain(|s| s.id != id);
        let removed = spaces.len() != before;
        drop(spaces);
        if removed {
            self.save();
        }
        removed
    }

    /// Add a member or change their role. The space owner can never be
    /// demoted or displaced through this path.
    pub fn upsert_member(&self, id: &str, user_id: &str, email: &str, role: &str) -> Option<Space> {
        let mut spaces = self.spaces.write().unwrap();
        let space = spaces.iter_mut().find(|s| s.id == id)?;
        if space.owner_id == user_id && role != ROLE_OWNER {
            return Some(space.clone()); // owner keeps the owner role
        }
        if let Some(m) = space.members.iter_mut().find(|m| m.user_id == user_id) {
            m.role = role.to_string();
            m.email = email.to_string();
        } else {
            space.members.push(SpaceMember {
                user_id: user_id.to_string(),
                email: email.to_string(),
                role: role.to_string(),
            });
        }
        space.updated_at = Utc::now();
        let out = space.clone();
        drop(spaces);
        self.save();
        Some(out)
    }

    /// Remove a member. The owner cannot be removed.
    pub fn remove_member(&self, id: &str, user_id: &str) -> Option<Space> {
        let mut spaces = self.spaces.write().unwrap();
        let space = spaces.iter_mut().find(|s| s.id == id)?;
        if space.owner_id == user_id {
            return None;
        }
        space.members.retain(|m| m.user_id != user_id);
        space.updated_at = Utc::now();
        let out = space.clone();
        drop(spaces);
        self.save();
        Some(out)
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
            client_id: None,
            responsible_user_id: None,
            created_by: "owner-1".to_string(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// Store with one space: owner-1 owns, editor-1 edits, viewer-1 views.
    fn store_with_space() -> (SpaceStore, String) {
        let spaces = SpaceStore::new();
        let space = spaces.create("Firm", "owner-1", "owner@example.com");
        spaces.upsert_member(&space.id, "editor-1", "editor@example.com", ROLE_EDITOR);
        spaces.upsert_member(&space.id, "viewer-1", "viewer@example.com", ROLE_VIEWER);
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
}
