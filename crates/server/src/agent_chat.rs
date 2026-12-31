//! Agent Chat threads (Piece 86).
//!
//! The one-box Agent Chat is a conversation, so its turns are
//! stored as threads — one owner-scoped record per conversation,
//! holding the user's messages, the agent's answers, and the
//! durable summaries of what each turn did (tool trace, citations,
//! linked run ids, linked edit-proposal ids). The heavy artifacts
//! themselves live where they always have: runs in the run store,
//! edit proposals in the edit store; a thread only links to them,
//! so an approval decided later still resolves against the live
//! edit record when the thread reloads.
//!
//! Persisted to `agent_chats.json` in the data directory, mirroring
//! the runs/edits stores (one JSON document, atomic tmp+rename).

use std::path::PathBuf;
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Threads kept per store (newest survive).
pub const THREADS_CAP: usize = 200;
/// Messages kept per thread (oldest of a very long thread drop).
pub const MESSAGES_CAP: usize = 200;
/// Stored message text cap.
pub const TEXT_CAP: usize = 60_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    /// user | assistant
    pub role: String,
    pub text: String,
    pub created_at: DateTime<Utc>,
    /// The agent run this assistant turn produced (run store id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Billed tokens of the turn (assistant messages).
    #[serde(default)]
    pub tokens: u64,
    /// finished | budget | budget_tokens | turn_cap | failed
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// The turn's tool-call trace (assistant messages).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace: Vec<legal_rag_rag::ToolTraceEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<legal_rag_rag::Citation>,
    /// Edit proposals this turn created (edit store ids).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edit_ids: Vec<String>,
    /// Document exports this turn created (export store ids,
    /// Piece 94) — rendered as download buttons under the answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub export_ids: Vec<String>,
    /// Documents the user referenced with this message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doc_ids: Vec<String>,
    /// Piece 98 — the turn's thinking traces, in turn order
    /// (assistant messages, Thinking toggle on). Shown as a
    /// collapsible "Thinking" section above the answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thinking: Vec<String>,
}

impl ChatMessage {
    pub fn user(text: &str, doc_ids: Vec<String>) -> Self {
        Self {
            role: "user".to_string(),
            text: cap_text(text),
            created_at: Utc::now(),
            run_id: None,
            tokens: 0,
            stopped: None,
            trace: Vec::new(),
            citations: Vec::new(),
            edit_ids: Vec::new(),
            export_ids: Vec::new(),
            doc_ids,
            thinking: Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn assistant(
        text: &str,
        run_id: Option<String>,
        tokens: u64,
        stopped: &str,
        trace: Vec<legal_rag_rag::ToolTraceEntry>,
        citations: Vec<legal_rag_rag::Citation>,
        edit_ids: Vec<String>,
        export_ids: Vec<String>,
    ) -> Self {
        Self {
            role: "assistant".to_string(),
            text: cap_text(text),
            created_at: Utc::now(),
            run_id,
            tokens,
            stopped: Some(stopped.to_string()),
            trace,
            citations,
            edit_ids,
            export_ids,
            doc_ids: Vec::new(),
            thinking: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatThread {
    pub id: String,
    pub owner_email: String,
    /// The Workspace (matter) the conversation is confined to.
    #[serde(default)]
    pub matter_id: Option<String>,
    /// Piece 97 — the thread's multi-Workspace selection: the
    /// Workspaces the user checked in the composer. Empty = the
    /// whole vault, or — for a pre-97 thread — derive from the
    /// single `matter_id` above.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matter_ids: Vec<String>,
    pub title: String,
    pub messages: Vec<ChatMessage>,
    /// Append-only session event log (Piece 88, the harness's
    /// session layer): the source the follow-up model context is
    /// projected from via `derive_context`. Absent in pre-88
    /// threads — those load with an empty log and fall back to the
    /// message-based context until new turns log events.
    #[serde(default)]
    pub events: Vec<legal_rag_rag::SessionEvent>,
    /// Piece 92 — the thread's agent profile (`full` | `research`
    /// | `drafting`): an admission filter over the harness
    /// registry for every run in this thread.
    #[serde(default = "default_profile")]
    pub profile: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn default_profile() -> String {
    "full".to_string()
}

/// A thread without its messages — the sidebar list row.
#[derive(Debug, Clone, Serialize)]
pub struct ChatThreadSummary {
    pub id: String,
    #[serde(default)]
    pub matter_id: Option<String>,
    pub title: String,
    pub message_count: usize,
    /// Piece 92 — the thread's agent profile key.
    #[serde(default = "default_profile")]
    pub profile: String,
    pub updated_at: DateTime<Utc>,
}

impl From<&ChatThread> for ChatThreadSummary {
    fn from(t: &ChatThread) -> Self {
        Self {
            id: t.id.clone(),
            matter_id: t.matter_id.clone(),
            title: t.title.clone(),
            message_count: t.messages.len(),
            profile: t.profile.clone(),
            updated_at: t.updated_at,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ChatData {
    threads: Vec<ChatThread>,
}

pub struct ChatStore {
    data: RwLock<ChatData>,
    path: PathBuf,
    /// Piece 92 — in-flight run cancellation flags, keyed by
    /// thread id. A flag exists only while a turn is executing;
    /// the cancel endpoint sets it, the tool loop reads it
    /// between steps.
    cancels: std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::atomic::AtomicBool>>>,
    /// Postgres writer (RDS). Attached by main.rs; when present,
    /// mutations write through to Postgres and `save()` is a no-op.
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

fn cap_text(s: &str) -> String {
    if s.chars().count() <= TEXT_CAP {
        s.to_string()
    } else {
        s.chars().take(TEXT_CAP).collect()
    }
}

fn title_of(first_message: &str) -> String {
    let t: String = first_message.trim().chars().take(80).collect();
    if t.is_empty() {
        "Agent chat".to_string()
    } else {
        t
    }
}

impl ChatStore {
    pub fn load(path: PathBuf) -> Self {
        let data: ChatData = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            data: RwLock::new(data),
            path,
            cancels: std::sync::Mutex::new(std::collections::HashMap::new()),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Empty store (no file backing); used with [`Self::restore`]
    /// when the state comes from Postgres.
    pub fn new() -> Self {
        Self {
            data: RwLock::new(ChatData::default()),
            path: PathBuf::new(),
            cancels: std::sync::Mutex::new(std::collections::HashMap::new()),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Replace the in-memory state with rows loaded from Postgres.
    pub fn restore(&self, threads: Vec<ChatThread>) {
        self.data.write().unwrap().threads = threads;
    }

    /// Attach the Postgres writer; after this, every mutation is
    /// written through and `save()` stops touching the JSON file.
    pub fn attach_db(&self, handle: crate::db::DbWriterHandle) {
        let _ = self.db.set(handle);
    }

    /// Enqueue a targeted bulk write. Callers hold the store
    /// lock (I7) so enqueue order matches mutation order.
    fn persist(&self, write: crate::db::DbWrite) {
        if let Some(h) = self.db.get() {
            h.enqueue_bulk(write);
        }
    }

    fn save(&self) {
        if self.db.get().is_some() || self.path.as_os_str().is_empty() {
            return;
        }
        if let Ok(data) = self.data.read() {
            if let Ok(bytes) = serde_json::to_vec(&*data) {
                let tmp = self.path.with_extension("json.tmp");
                if std::fs::write(&tmp, bytes).is_ok() {
                    let _ = std::fs::rename(tmp, &self.path);
                }
            }
        }
    }

    /// Open a new thread; its title comes from the first message.
    pub fn create(&self, owner_email: &str, matter_id: Option<String>, first_message: &str) -> ChatThread {
        let now = Utc::now();
        let thread = ChatThread {
            id: legal_rag_common::new_id(),
            owner_email: owner_email.to_string(),
            matter_id,
            matter_ids: Vec::new(),
            title: title_of(first_message),
            messages: Vec::new(),
            events: Vec::new(),
            profile: default_profile(),
            created_at: now,
            updated_at: now,
        };
        let drained: Vec<String>;
        {
            let mut data = self.data.write().unwrap();
            data.threads.push(thread.clone());
            // (persist below, still under the lock)
            if data.threads.len() > THREADS_CAP {
                let excess = data.threads.len() - THREADS_CAP;
                drained = data
                    .threads
                    .iter()
                    .take(excess)
                    .map(|t| t.id.clone())
                    .collect();
                data.threads.drain(0..excess);
            } else {
                drained = Vec::new();
            }
            self.persist(crate::db_sql::upsert_thread(&thread));
            for id in &drained {
                self.persist(crate::db_sql::delete_thread(id));
            }
        }
        self.save();
        thread
    }

    /// Append one message; returns the updated thread, or None when
    /// the thread is not the owner's.
    pub fn append(&self, owner_email: &str, thread_id: &str, message: ChatMessage) -> Option<ChatThread> {
        let mut data = self.data.write().unwrap();
        let t = data
            .threads
            .iter_mut()
            .find(|t| t.id == thread_id && t.owner_email == owner_email)?;
        t.messages.push(message);
        if t.messages.len() > MESSAGES_CAP {
            let excess = t.messages.len() - MESSAGES_CAP;
            t.messages.drain(0..excess);
        }
        t.updated_at = Utc::now();
        let out = t.clone();
        self.persist(crate::db_sql::upsert_thread(&out));
        drop(data);
        self.save();
        Some(out)
    }

    /// Append session events to a thread's log (Piece 88);
    /// returns the updated thread, or None when the thread is not
    /// the owner's.
    pub fn append_events(
        &self,
        owner_email: &str,
        thread_id: &str,
        events: Vec<legal_rag_rag::SessionEvent>,
    ) -> Option<ChatThread> {
        if events.is_empty() {
            return self.get(owner_email, thread_id);
        }
        let mut data = self.data.write().unwrap();
        let t = data
            .threads
            .iter_mut()
            .find(|t| t.id == thread_id && t.owner_email == owner_email)?;
        t.events.extend(events);
        t.updated_at = Utc::now();
        let out = t.clone();
        self.persist(crate::db_sql::upsert_thread(&out));
        drop(data);
        self.save();
        Some(out)
    }

    /// Piece 91 — replace a thread's whole session log (context
    /// compaction persists the folded log so the thread stays
    /// bounded; the fold itself is computed by
    /// `legal_rag_rag::compact_events`). Owner-checked like every
    /// other store operation.
    pub fn replace_events(
        &self,
        owner_email: &str,
        thread_id: &str,
        events: Vec<legal_rag_rag::SessionEvent>,
    ) -> Option<ChatThread> {
        let mut data = self.data.write().unwrap();
        let t = data
            .threads
            .iter_mut()
            .find(|t| t.id == thread_id && t.owner_email == owner_email)?;
        t.events = events;
        t.updated_at = Utc::now();
        let out = t.clone();
        self.persist(crate::db_sql::upsert_thread(&out));
        drop(data);
        self.save();
        Some(out)
    }

    /// Piece 92 — set a thread's agent profile (normalized by
    /// the caller via the harness). Owner-checked.
    pub fn set_profile(&self, owner_email: &str, thread_id: &str, profile: &str) -> Option<ChatThread> {
        let mut data = self.data.write().unwrap();
        let t = data
            .threads
            .iter_mut()
            .find(|t| t.id == thread_id && t.owner_email == owner_email)?;
        t.profile = profile.to_string();
        t.updated_at = Utc::now();
        let out = t.clone();
        self.persist(crate::db_sql::upsert_thread(&out));
        drop(data);
        self.save();
        Some(out)
    }

    /// Piece 97 — persist the thread's Workspace selection: the
    /// filing Workspace (`matter_id`, the first selected) and the
    /// full multi-Workspace selection (`matter_ids`). Owner-checked.
    pub fn set_scope(
        &self,
        owner_email: &str,
        thread_id: &str,
        matter_id: Option<String>,
        matter_ids: Vec<String>,
    ) -> Option<ChatThread> {
        let mut data = self.data.write().unwrap();
        let t = data
            .threads
            .iter_mut()
            .find(|t| t.id == thread_id && t.owner_email == owner_email)?;
        t.matter_id = matter_id;
        t.matter_ids = matter_ids;
        t.updated_at = Utc::now();
        let out = t.clone();
        self.persist(crate::db_sql::upsert_thread(&out));
        drop(data);
        self.save();
        Some(out)
    }

    /// Piece 92 — fork a thread: a new thread inheriting the
    /// first `message_count` messages and the first `event_count`
    /// session events (the caller computes the turn-aligned
    /// event cut). The fork's context projection derives from
    /// the copied log, exactly like the original's would.
    pub fn fork(
        &self,
        owner_email: &str,
        thread_id: &str,
        message_count: usize,
        event_count: usize,
    ) -> Option<ChatThread> {
        let now = Utc::now();
        let mut data = self.data.write().unwrap();
        let src = data
            .threads
            .iter()
            .find(|t| t.id == thread_id && t.owner_email == owner_email)?;
        let forked = ChatThread {
            id: legal_rag_common::new_id(),
            owner_email: src.owner_email.clone(),
            matter_id: src.matter_id.clone(),
            matter_ids: src.matter_ids.clone(),
            title: format!("{} (fork)", src.title),
            messages: src.messages.iter().take(message_count).cloned().collect(),
            events: src.events.iter().take(event_count).cloned().collect(),
            profile: src.profile.clone(),
            created_at: now,
            updated_at: now,
        };
        let drained: Vec<String>;
        data.threads.push(forked.clone());
        if data.threads.len() > THREADS_CAP {
            let excess = data.threads.len() - THREADS_CAP;
            drained = data
                .threads
                .iter()
                .take(excess)
                .map(|t| t.id.clone())
                .collect();
            data.threads.drain(0..excess);
        } else {
            drained = Vec::new();
        }
        self.persist(crate::db_sql::upsert_thread(&forked));
        for id in &drained {
            self.persist(crate::db_sql::delete_thread(id));
        }
        drop(data);
        self.save();
        Some(forked)
    }

    /// Piece 92 — register the cancellation flag for a thread's
    /// in-flight turn; the returned flag is handed to the tool
    /// loop. Replaces any stale flag for the thread.
    pub fn register_cancel(&self, thread_id: &str) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.cancels
            .lock()
            .unwrap()
            .insert(thread_id.to_string(), flag.clone());
        flag
    }

    /// Piece 92 — request cancellation of a thread's in-flight
    /// turn. Returns true when a turn was actually in flight.
    pub fn cancel(&self, thread_id: &str) -> bool {
        match self.cancels.lock().unwrap().get(thread_id) {
            Some(flag) => {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    /// Piece 92 — clear a thread's cancellation flag when its
    /// turn ends (called on every exit path of a turn).
    pub fn clear_cancel(&self, thread_id: &str) {
        self.cancels.lock().unwrap().remove(thread_id);
    }

    /// One thread, owner-checked.
    pub fn get(&self, owner_email: &str, id: &str) -> Option<ChatThread> {
        let data = self.data.read().unwrap();
        data.threads
            .iter()
            .find(|t| t.id == id && t.owner_email == owner_email)
            .cloned()
    }

    /// The owner's threads, most recently updated first.
    pub fn list_for(&self, owner_email: &str, limit: usize) -> Vec<ChatThreadSummary> {
        let data = self.data.read().unwrap();
        let mut mine: Vec<&ChatThread> = data
            .threads
            .iter()
            .filter(|t| t.owner_email == owner_email)
            .collect();
        mine.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        mine.into_iter()
            .take(limit.clamp(1, 200))
            .map(ChatThreadSummary::from)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> ChatStore {
        let name = std::thread::current().name().unwrap_or("t").replace(|c: char| !c.is_alphanumeric(), "_");
        ChatStore::load(PathBuf::from(format!(
            "/tmp/legal-rag-agent-chat-test-{}-{name}.json",
            std::process::id()
        )))
    }

    #[test]
    fn threads_append_and_stay_owner_scoped() {
        let s = store();
        let t = s.create("a@x.test", Some("m-1".to_string()), "change the notice period in the tenancy note");
        assert_eq!(t.title, "change the notice period in the tenancy note");
        assert_eq!(t.matter_id.as_deref(), Some("m-1"));
        let t = s.append("a@x.test", &t.id, ChatMessage::user("change the notice period", vec!["doc-1".into()])).unwrap();
        assert_eq!(t.messages.len(), 1);
        assert_eq!(t.messages[0].doc_ids, vec!["doc-1".to_string()]);
        let t = s
            .append(
                "a@x.test",
                &t.id,
                ChatMessage::assistant(
                    "Proposed.",
                    Some("run-1".into()),
                    1234,
                    "finished",
                    Vec::new(),
                    Vec::new(),
                    vec!["edit-1".into()],
                    vec!["export-1".into()],
                ),
            )
            .unwrap();
        assert_eq!(t.messages.len(), 2);
        assert_eq!(t.messages[1].run_id.as_deref(), Some("run-1"));
        assert_eq!(t.messages[1].edit_ids, vec!["edit-1".to_string()]);
        assert_eq!(t.messages[1].export_ids, vec!["export-1".to_string()]);
        // Another owner can neither read nor append.
        assert!(s.get("b@x.test", &t.id).is_none());
        assert!(s.append("b@x.test", &t.id, ChatMessage::user("intrude", vec![])).is_none());
        // Summaries list newest first and count messages.
        let list = s.list_for("a@x.test", 50);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].message_count, 2);
        // The thread survives a reload from disk.
        let s2 = ChatStore::load(s.path.clone());
        assert_eq!(s2.get("a@x.test", &t.id).unwrap().messages.len(), 2);
    }

    #[test]
    fn fork_inherits_a_prefix_and_diverges() {
        use legal_rag_rag::SessionEvent as S;
        let s = store();
        let t = s.create("a@x.test", None, "first question");
        let t = s.append("a@x.test", &t.id, ChatMessage::user("first question", vec![])).unwrap();
        let t = s
            .append(
                "a@x.test",
                &t.id,
                ChatMessage::assistant("first answer", Some("r1".into()), 10, "finished", vec![], vec![], vec![], vec![]),
            )
            .unwrap();
        let t = s.append("a@x.test", &t.id, ChatMessage::user("second question", vec![])).unwrap();
        let _ = s.append(
            "a@x.test",
            &t.id,
            ChatMessage::assistant("second answer", Some("r2".into()), 10, "finished", vec![], vec![], vec![], vec![]),
        );
        s.append_events(
            "a@x.test",
            &t.id,
            vec![
                S::UserMessage { text: "first question".into() },
                S::TurnStart { goal: "first question".into() },
                S::AssistantMessage { text: "first answer".into() },
                S::TurnEnd { stopped: "finished".into() },
                S::UserMessage { text: "second question".into() },
                S::TurnStart { goal: "second question".into() },
                S::AssistantMessage { text: "second answer".into() },
                S::TurnEnd { stopped: "finished".into() },
            ],
        );
        // Fork after the first turn: 2 messages, 4 events.
        let forked = s.fork("a@x.test", &t.id, 2, 4).unwrap();
        assert_ne!(forked.id, t.id);
        assert_eq!(forked.messages.len(), 2);
        assert_eq!(forked.events.len(), 4);
        assert!(forked.title.ends_with("(fork)"));
        let ctx = legal_rag_rag::derive_context(&forked.events);
        assert!(ctx.contains("first question"), "{ctx}");
        assert!(!ctx.contains("second question"), "the fork must not inherit later turns: {ctx}");
        // The original is untouched; forks are owner-scoped.
        assert_eq!(s.get("a@x.test", &t.id).unwrap().messages.len(), 4);
        assert!(s.fork("b@x.test", &t.id, 2, 4).is_none());
        // Profile persists and is inherited by the fork.
        s.set_profile("a@x.test", &t.id, "research");
        let forked2 = s.fork("a@x.test", &t.id, 2, 4).unwrap();
        assert_eq!(forked2.profile, "research");
        let s2 = ChatStore::load(s.path.clone());
        assert_eq!(s2.get("a@x.test", &t.id).unwrap().profile, "research");
    }

    #[test]
    fn matter_ids_persist_fork_and_legacy_default() {
        // Piece 97 — a multi-Workspace selection persists on the
        // thread, survives a reload, and is inherited by forks;
        // a pre-97 thread (no matter_ids field at all) loads with
        // an empty selection, deriving from its single matter_id.
        let s = store();
        let t = s.create("a@x.test", Some("m-1".to_string()), "scoped question");
        assert!(t.matter_ids.is_empty(), "a fresh thread selects the whole vault");
        let t = s
            .set_scope("a@x.test", &t.id, Some("m-1".to_string()), vec!["m-1".to_string(), "m-2".to_string()])
            .unwrap();
        assert_eq!(t.matter_id.as_deref(), Some("m-1"), "the FIRST selected Workspace is the filing Workspace");
        assert_eq!(t.matter_ids, vec!["m-1".to_string(), "m-2".to_string()]);
        let s2 = ChatStore::load(s.path.clone());
        let t2 = s2.get("a@x.test", &t.id).unwrap();
        assert_eq!(t2.matter_ids, vec!["m-1".to_string(), "m-2".to_string()]);
        let forked = s2.fork("a@x.test", &t.id, 0, 0).unwrap();
        assert_eq!(forked.matter_ids, vec!["m-1".to_string(), "m-2".to_string()]);
        assert_eq!(forked.matter_id.as_deref(), Some("m-1"));
        // Another owner cannot change the scope.
        assert!(s2
            .set_scope("b@x.test", &t.id, Some("m-9".to_string()), vec!["m-9".to_string()])
            .is_none());
        // Legacy thread JSON with no matter_ids field at all.
        let path = PathBuf::from(format!(
            "/tmp/legal-rag-agent-chat-legacy97-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let legacy = r#"{"threads":[{"id":"t-old","owner_email":"a@x.test","matter_id":"m-7","title":"Old thread","messages":[],"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}]}"#;
        std::fs::write(&path, legacy).unwrap();
        let s3 = ChatStore::load(path);
        let old = s3.get("a@x.test", "t-old").expect("legacy thread loads");
        assert!(old.matter_ids.is_empty(), "absent matter_ids defaults to empty, not a crash");
        assert_eq!(old.matter_id.as_deref(), Some("m-7"));
    }

    #[test]
    fn cancel_flags_are_per_thread_and_clear() {
        let s = store();
        let t = s.create("a@x.test", None, "q");
        assert!(!s.cancel(&t.id), "nothing in flight yet");
        let flag = s.register_cancel(&t.id);
        assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
        assert!(s.cancel(&t.id), "a turn is in flight");
        assert!(flag.load(std::sync::atomic::Ordering::SeqCst), "the loop's flag is set");
        s.clear_cancel(&t.id);
        assert!(!s.cancel(&t.id), "cleared with the turn");
    }

    #[test]
    fn legacy_threads_without_events_load_and_gain_a_log() {
        // A pre-Piece-88 agent_chats.json thread has no `events`
        // field at all; it must still load, with an empty log.
        let path = PathBuf::from(format!(
            "/tmp/legal-rag-agent-chat-legacy-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let legacy = r#"{"threads":[{"id":"t-old","owner_email":"a@x.test","matter_id":null,"title":"Old thread","messages":[],"created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}]}"#;
        std::fs::write(&path, legacy).unwrap();
        let s = ChatStore::load(path.clone());
        let t = s.get("a@x.test", "t-old").expect("legacy thread loads");
        assert!(t.events.is_empty());
        // New turns append events; the log persists across reload.
        let t = s
            .append_events(
                "a@x.test",
                "t-old",
                vec![
                    legal_rag_rag::SessionEvent::UserMessage { text: "hi".to_string() },
                    legal_rag_rag::SessionEvent::TurnEnd { stopped: "finished".to_string() },
                ],
            )
            .unwrap();
        assert_eq!(t.events.len(), 2);
        let s2 = ChatStore::load(path);
        assert_eq!(s2.get("a@x.test", "t-old").unwrap().events.len(), 2);
        // Another owner cannot append events.
        assert!(s2
            .append_events(
                "b@x.test",
                "t-old",
                vec![legal_rag_rag::SessionEvent::UserMessage { text: "intrude".to_string() }]
            )
            .is_none());
    }
}
