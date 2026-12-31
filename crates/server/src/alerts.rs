//! Workspace alerts (Piece 79): case and query watches anchored to a
//! Workspace (matter). A watch is re-run periodically against the vault
//! and the web; anything cited that the watch has not seen before lands
//! as a hit for the owner. The FIRST check of a watch only establishes
//! its baseline — everything already there is marked seen and produces
//! no hits — so a new watch never floods the owner with old material.
//!
//! Persisted to `alerts.json` in the data directory, mirroring the
//! prompts/templates stores (one JSON document, atomic tmp+rename save).

use std::path::PathBuf;
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// How many citation keys a watch remembers. Once the cap is hit the
/// oldest keys fall off — a very old source could then re-fire once,
/// which is the acceptable price of a bounded store.
pub const SEEN_CAP: usize = 500;
/// Hits kept per watch (newest first when listed).
pub const HITS_PER_WATCH_CAP: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertWatch {
    pub id: String,
    pub owner_email: String,
    /// The Workspace (matter) this watch belongs to.
    pub matter_id: String,
    /// `case` | `query`
    pub kind: String,
    /// Case name / citation, or the legal question being watched.
    pub text: String,
    pub created_at: DateTime<Utc>,
    /// `None` until the first check establishes the baseline.
    #[serde(default)]
    pub last_checked_at: Option<DateTime<Utc>>,
    /// Citation keys (chunk ids) this watch has already seen.
    #[serde(default)]
    pub seen_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertHit {
    pub id: String,
    pub watch_id: String,
    /// The citation key (chunk id) that fired this hit.
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub snippet: String,
    /// Origin URL for web hits; `None` for vault hits.
    #[serde(default)]
    pub url: Option<String>,
    /// `corpus` | `web`
    pub source: String,
    pub found_at: DateTime<Utc>,
    #[serde(default)]
    pub read: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct AlertData {
    watches: Vec<AlertWatch>,
    hits: Vec<AlertHit>,
}

pub struct AlertStore {
    data: RwLock<AlertData>,
    path: PathBuf,
}

impl AlertStore {
    pub fn load(path: PathBuf) -> Self {
        let data: AlertData = crate::json_store::load(&path);
        Self {
            data: RwLock::new(data),
            path,
        }
    }

    /// Re-read the file (standby promotion reload, C1).
    pub fn reload(&self) {
        *self.data.write().unwrap() = crate::json_store::load(&self.path);
    }

    fn save(&self) {
        if let Ok(data) = self.data.read() {
            crate::json_store::save(&self.path, &*data, false);
        }
    }

    pub fn create(
        &self,
        owner_email: &str,
        matter_id: &str,
        kind: &str,
        text: &str,
    ) -> AlertWatch {
        let watch = AlertWatch {
            id: legal_rag_common::new_id(),
            owner_email: owner_email.to_string(),
            matter_id: matter_id.to_string(),
            kind: if kind == "case" { "case" } else { "query" }.to_string(),
            text: text.trim().to_string(),
            created_at: Utc::now(),
            last_checked_at: None,
            seen_keys: Vec::new(),
        };
        {
            let mut data = self.data.write().unwrap();
            data.watches.push(watch.clone());
        }
        self.save();
        watch
    }

    pub fn get(&self, id: &str) -> Option<AlertWatch> {
        self.data
            .read()
            .unwrap()
            .watches
            .iter()
            .find(|w| w.id == id)
            .cloned()
    }

    /// Watches owned by `owner_email`, optionally narrowed to one matter.
    pub fn list_for(&self, owner_email: &str, matter_id: Option<&str>) -> Vec<AlertWatch> {
        let mut out: Vec<AlertWatch> = self
            .data
            .read()
            .unwrap()
            .watches
            .iter()
            .filter(|w| w.owner_email == owner_email)
            .filter(|w| matter_id.map(|m| w.matter_id == m).unwrap_or(true))
            .cloned()
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    /// Every watch, for the background checker.
    pub fn all_watches(&self) -> Vec<AlertWatch> {
        self.data.read().unwrap().watches.clone()
    }

    /// Delete a watch (owner-scoped) together with its hits.
    pub fn delete(&self, owner_email: &str, id: &str) -> bool {
        let removed = {
            let mut data = self.data.write().unwrap();
            let before = data.watches.len();
            data.watches
                .retain(|w| !(w.id == id && w.owner_email == owner_email));
            if data.watches.len() != before {
                data.hits.retain(|h| h.watch_id != id);
                true
            } else {
                false
            }
        };
        if removed {
            self.save();
        }
        removed
    }

    /// Record a completed check: fold `observed_keys` into the watch's
    /// seen set and append `new_hits` (already filtered to unseen keys
    /// by the caller). Returns how many hits were stored.
    pub fn record_check(
        &self,
        watch_id: &str,
        observed_keys: Vec<String>,
        new_hits: Vec<AlertHit>,
    ) -> usize {
        let stored = {
            let mut data = self.data.write().unwrap();
            let Some(watch) = data.watches.iter_mut().find(|w| w.id == watch_id) else {
                return 0;
            };
            for key in observed_keys {
                if !watch.seen_keys.contains(&key) {
                    watch.seen_keys.push(key);
                }
            }
            if watch.seen_keys.len() > SEEN_CAP {
                let excess = watch.seen_keys.len() - SEEN_CAP;
                watch.seen_keys.drain(0..excess);
            }
            watch.last_checked_at = Some(Utc::now());
            let n = new_hits.len();
            data.hits.extend(new_hits);
            // Bound hits per watch, oldest first out.
            let mut mine: Vec<(DateTime<Utc>, String)> = data
                .hits
                .iter()
                .filter(|h| h.watch_id == watch_id)
                .map(|h| (h.found_at, h.id.clone()))
                .collect();
            if mine.len() > HITS_PER_WATCH_CAP {
                mine.sort();
                let excess = mine.len() - HITS_PER_WATCH_CAP;
                let drop: std::collections::HashSet<String> =
                    mine.into_iter().take(excess).map(|(_, id)| id).collect();
                data.hits.retain(|h| !drop.contains(&h.id));
            }
            n
        };
        self.save();
        stored
    }

    /// Hits for one watch, newest first.
    pub fn hits_for(&self, watch_id: &str) -> Vec<AlertHit> {
        let mut out: Vec<AlertHit> = self
            .data
            .read()
            .unwrap()
            .hits
            .iter()
            .filter(|h| h.watch_id == watch_id)
            .cloned()
            .collect();
        out.sort_by(|a, b| b.found_at.cmp(&a.found_at));
        out
    }

    pub fn unread_count(&self, owner_email: &str, matter_id: &str) -> usize {
        let data = self.data.read().unwrap();
        let watch_ids: std::collections::HashSet<&str> = data
            .watches
            .iter()
            .filter(|w| w.owner_email == owner_email && w.matter_id == matter_id)
            .map(|w| w.id.as_str())
            .collect();
        data.hits
            .iter()
            .filter(|h| watch_ids.contains(h.watch_id.as_str()) && !h.read)
            .count()
    }

    /// Mark every hit of a watch read (owner-scoped via the watch).
    pub fn mark_watch_read(&self, owner_email: &str, watch_id: &str) -> bool {
        let changed = {
            let mut data = self.data.write().unwrap();
            let owned = data
                .watches
                .iter()
                .any(|w| w.id == watch_id && w.owner_email == owner_email);
            if !owned {
                return false;
            }
            let mut any = false;
            for h in data.hits.iter_mut().filter(|h| h.watch_id == watch_id) {
                if !h.read {
                    h.read = true;
                    any = true;
                }
            }
            any
        };
        if changed {
            self.save();
        }
        changed
    }
}

// ---------------------------------------------------------- reminders ---

/// One due in-app reminder for a hearing or an open task. Derived
/// on read, never stored: the list is idempotent, so one member
/// polling it cannot consume another member's reminders.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reminder {
    /// Deterministic per record per rule: `hearing:{id}:{rule}`.
    pub id: String,
    /// `hearing` | `task`
    pub kind: String,
    /// The task's kind (`task` | `deadline` | `limitation`) so the
    /// frontend can render limitation reminders distinct; `None`
    /// for hearings.
    #[serde(default)]
    pub task_kind: Option<String>,
    pub record_id: String,
    pub matter_id: String,
    pub space_id: String,
    /// Hearing purpose (or "Hearing"), or the task title.
    pub title: String,
    /// The hearing / due instant (UTC; displayed Asia/Kolkata).
    pub at: DateTime<Utc>,
    /// `7d` | `1d` | `morning_of` | `overdue`
    pub rule: String,
}

/// Asia/Kolkata is UTC+05:30 year-round (no DST), so a fixed offset
/// is exact and no timezone database dependency is needed.
fn ist() -> chrono::FixedOffset {
    chrono::FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap()
}

/// The rule due for an event at `at`, by IST calendar day — a
/// window, not exact days, so missing the exact 7d/1d day (not
/// logged in) still catches up: 2–7 days out is `7d`, tomorrow
/// `1d`, the event's IST day `morning_of`, and 1–7 days past
/// `overdue` (until the task is done / the hearing gets an
/// outcome). Older overdue work stays on the dashboard/Tasks
/// lists, which have no window.
fn reminder_rule(at: DateTime<Utc>, now: DateTime<Utc>) -> Option<&'static str> {
    let days = (at.with_timezone(&ist()).date_naive()
        - now.with_timezone(&ist()).date_naive())
    .num_days();
    match days {
        2..=7 => Some("7d"),
        1 => Some("1d"),
        0 => Some("morning_of"),
        -7..=-1 => Some("overdue"),
        _ => None,
    }
}

/// Reminders due at `now` across every hearing and open dated task
/// in the store, soonest first, deduplicated per record per rule.
/// Callers must filter to cases the user may read (routes do).
/// In-app only: there is no mail sender in this codebase, so no
/// email reminders are sent (documented in .env.example).
pub fn due_reminders(store: &crate::cases::CaseStore, now: DateTime<Utc>) -> Vec<Reminder> {
    let mut out: Vec<Reminder> = Vec::new();
    for h in store.all_hearings() {
        // A hearing with an outcome is history, even if its date
        // is still future (I3): it never reminds.
        if h.outcome.is_some() {
            continue;
        }
        if let Some(rule) = reminder_rule(h.hearing_at, now) {
            out.push(Reminder {
                id: format!("hearing:{}:{rule}", h.id),
                kind: "hearing".to_string(),
                task_kind: None,
                record_id: h.id,
                matter_id: h.matter_id,
                space_id: h.space_id,
                title: if h.purpose.trim().is_empty() {
                    "Hearing".to_string()
                } else {
                    h.purpose
                },
                at: h.hearing_at,
                rule: rule.to_string(),
            });
        }
    }
    for t in store.all_tasks() {
        if t.status != "open" {
            continue;
        }
        let Some(due_at) = t.due_at else { continue };
        if let Some(rule) = reminder_rule(due_at, now) {
            out.push(Reminder {
                id: format!("task:{}:{rule}", t.id),
                kind: "task".to_string(),
                task_kind: Some(t.kind),
                record_id: t.id,
                matter_id: t.matter_id,
                space_id: t.space_id,
                title: t.title,
                at: due_at,
                rule: rule.to_string(),
            });
        }
    }
    out.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
    let mut seen = std::collections::HashSet::new();
    out.retain(|r| seen.insert(r.id.clone()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> AlertStore {
        let path = std::env::temp_dir()
            .join(format!("alerts-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        AlertStore::load(path)
    }

    fn hit(watch_id: &str, key: &str) -> AlertHit {
        AlertHit {
            id: legal_rag_common::new_id(),
            watch_id: watch_id.to_string(),
            key: key.to_string(),
            title: format!("Doc {key}"),
            snippet: "snippet".to_string(),
            url: None,
            source: "corpus".to_string(),
            found_at: Utc::now(),
            read: false,
        }
    }

    #[test]
    fn create_list_delete_are_owner_scoped() {
        let s = store();
        let w = s.create("a@test.io", "m1", "case", "State v. Rao");
        assert_eq!(s.list_for("a@test.io", None).len(), 1);
        assert_eq!(s.list_for("b@test.io", None).len(), 0);
        assert_eq!(s.list_for("a@test.io", Some("m1")).len(), 1);
        assert_eq!(s.list_for("a@test.io", Some("other")).len(), 0);
        assert!(!s.delete("b@test.io", &w.id), "not the owner");
        assert!(s.delete("a@test.io", &w.id));
        assert_eq!(s.list_for("a@test.io", None).len(), 0);
    }

    #[test]
    fn record_check_baselines_then_reports_only_new() {
        let s = store();
        let w = s.create("a@test.io", "m1", "query", "Is X maintainable?");
        // Baseline check: everything observed becomes seen, no hits stored.
        let n = s.record_check(&w.id, vec!["k1".into(), "k2".into()], vec![]);
        assert_eq!(n, 0);
        let after = s.get(&w.id).unwrap();
        assert!(after.last_checked_at.is_some());
        assert_eq!(after.seen_keys.len(), 2);
        // Second check: k2 already seen, k3 new with a hit.
        let n = s.record_check(
            &w.id,
            vec!["k2".into(), "k3".into()],
            vec![hit(&w.id, "k3")],
        );
        assert_eq!(n, 1);
        let hits = s.hits_for(&w.id);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "k3");
        assert_eq!(s.unread_count("a@test.io", "m1"), 1);
        assert!(s.mark_watch_read("a@test.io", &w.id));
        assert_eq!(s.unread_count("a@test.io", "m1"), 0);
    }

    // ------------------------------------------------------ reminders ---

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn reminder_hearing(id: &str, at: &str) -> crate::cases::Hearing {
        crate::cases::Hearing {
            id: id.to_string(),
            matter_id: "m-1".to_string(),
            space_id: "space-1".to_string(),
            hearing_at: utc(at),
            court: None,
            bench: None,
            purpose: "Arguments".to_string(),
            outcome: None,
            next_date: None,
            next_hearing_id: None,
            order_document_id: None,
            source: None,
            created_by: "user-1".to_string(),
            created_at: utc("2027-01-01T00:00:00Z"),
            updated_at: utc("2027-01-01T00:00:00Z"),
        }
    }

    fn reminder_task(id: &str, due_at: Option<&str>, status: &str) -> crate::cases::CaseTask {
        crate::cases::CaseTask {
            id: id.to_string(),
            matter_id: "m-1".to_string(),
            space_id: "space-1".to_string(),
            title: "File reply".to_string(),
            due_at: due_at.map(utc),
            assignee_user_id: None,
            status: status.to_string(),
            priority: "normal".to_string(),
            kind: "deadline".to_string(),
            completed_at: None,
            completion_note: None,
            created_by: "user-1".to_string(),
            created_at: utc("2027-01-01T00:00:00Z"),
            updated_at: utc("2027-01-01T00:00:00Z"),
        }
    }

    #[test]
    fn reminder_window_catches_up_and_overdue_persists() {
        // Hearing and open task both at 2027-01-15 10:00 IST
        // (04:30 UTC); a done task and an undated task never remind.
        // The hearing row is duplicated in the store: still one
        // reminder per record per rule.
        let hearing = reminder_hearing("h-1", "2027-01-15T04:30:00Z");
        // I3: a future hearing with an outcome never reminds.
        let mut done = reminder_hearing("h-done", "2027-01-15T04:30:00Z");
        done.outcome = Some("Adjourned".to_string());
        let store = crate::cases::CaseStore::new();
        store.restore(
            vec![],
            vec![hearing.clone(), hearing, done],
            vec![
                reminder_task("t-1", Some("2027-01-15T04:30:00Z"), "open"),
                reminder_task("t-done", Some("2027-01-15T04:30:00Z"), "done"),
                reminder_task("t-undated", None, "open"),
            ],
            vec![],
            vec![],
            vec![],
            vec![],
        );
        // Window, not exact days: 8..=13 is the 7d catch-up (missed
        // exact day still shows), 14 = 1d, 15 = morning_of, and
        // 16..=22 overdue persists until done / outcome recorded.
        // Day 7 (8 days out) and day 23 (8 days past) are outside.
        let mut fired: Vec<(u32, String, String)> = Vec::new();
        for day in 7..=23 {
            let now = utc(&format!("2027-01-{day:02}T03:30:00Z"));
            for r in due_reminders(&store, now) {
                fired.push((day, r.record_id, r.rule));
            }
        }
        let expect = |day: u32, rule: &str| {
            vec![
                (day, "h-1".to_string(), rule.to_string()),
                (day, "t-1".to_string(), rule.to_string()),
            ]
        };
        let mut want = Vec::new();
        for day in 8..=13 { want.extend(expect(day, "7d")); }
        want.extend(expect(14, "1d"));
        want.extend(expect(15, "morning_of"));
        for day in 16..=22 { want.extend(expect(day, "overdue")); }
        assert_eq!(fired, want);
    }

    #[test]
    fn morning_of_uses_ist() {
        // Hearing 2027-01-15 10:00 IST (04:30 UTC).
        let store = crate::cases::CaseStore::new();
        store.restore(
            vec![],
            vec![reminder_hearing("h-1", "2027-01-15T04:30:00Z")],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
        );
        // 2027-01-14 23:59 IST: still the day before.
        let before = due_reminders(&store, utc("2027-01-14T18:29:00Z"));
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].rule, "1d");
        // 2027-01-15 00:30 IST (still 2027-01-14 in UTC): morning-of.
        let morning = due_reminders(&store, utc("2027-01-14T19:00:00Z"));
        assert_eq!(morning.len(), 1);
        assert_eq!(morning[0].rule, "morning_of");
        assert_eq!(morning[0].kind, "hearing");
        // After the hearing instant, same IST day, no outcome yet:
        // still shown (past hearing not yet handled).
        let after = due_reminders(&store, utc("2027-01-15T05:00:00Z"));
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].rule, "morning_of");
    }

    #[test]
    fn reminder_task_kind_distinguishes_limitation() {
        // Limitation vs ordinary task vs hearing, all due the same
        // IST day: only the task's own kind rides along, hearings
        // carry null — the frontend keys its rendering off this.
        let mut limitation = reminder_task("t-lim", Some("2027-01-15T04:30:00Z"), "open");
        limitation.kind = "limitation".to_string();
        let mut ordinary = reminder_task("t-plain", Some("2027-01-15T04:30:00Z"), "open");
        ordinary.kind = "task".to_string();
        let store = crate::cases::CaseStore::new();
        store.restore(
            vec![],
            vec![reminder_hearing("h-1", "2027-01-15T04:30:00Z")],
            vec![limitation, ordinary],
            vec![],
            vec![],
            vec![],
            vec![],
        );
        let due = due_reminders(&store, utc("2027-01-14T03:30:00Z"));
        let kind_of = |id: &str| {
            due.iter()
                .find(|r| r.record_id == id)
                .unwrap()
                .task_kind
                .clone()
        };
        assert_eq!(kind_of("h-1"), None);
        assert_eq!(kind_of("t-lim").as_deref(), Some("limitation"));
        assert_eq!(kind_of("t-plain").as_deref(), Some("task"));
        // Serialized payload: null for the hearing, string for tasks.
        let json = serde_json::to_value(&due).unwrap();
        let field = |id: &str| {
            json.as_array()
                .unwrap()
                .iter()
                .find(|r| r["record_id"] == id)
                .unwrap()["task_kind"]
                .clone()
        };
        assert!(field("h-1").is_null());
        assert_eq!(field("t-lim"), "limitation");
        assert_eq!(field("t-plain"), "task");
    }

    #[test]
    fn delete_removes_hits_too() {
        let s = store();
        let w = s.create("a@test.io", "m1", "case", "Rao v. State");
        s.record_check(&w.id, vec!["k1".into()], vec![hit(&w.id, "k1")]);
        assert_eq!(s.hits_for(&w.id).len(), 1);
        assert!(s.delete("a@test.io", &w.id));
        assert_eq!(s.hits_for(&w.id).len(), 0);
    }
}
