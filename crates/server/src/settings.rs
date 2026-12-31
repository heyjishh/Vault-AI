//! Admin customization settings: how the user panel looks and answers.
//!
//! Persisted atomically to `settings.json` in the data dir. Everything
//! here is admin-controlled from the Command Center:
//! - the default query mode (users never see the mode picker),
//! - an optional system-prompt override for answers,
//! - the LLM model (hot-swappable) and embedding model (applies at boot),
//! - branding (product name + tagline) for the user panel,
//! - custom sidebar tabs (external links or markdown pages).

use std::path::PathBuf;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Brand {
    pub product_name: String,
    pub tagline: String,
}

impl Default for Brand {
    fn default() -> Self {
        Self {
            product_name: "Juris Vault AI".to_string(),
            tagline: "Legal Research, With Memory".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabKind {
    Link,
    Page,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiTab {
    pub id: String,
    pub label: String,
    pub kind: TabKind,
    /// For `Link` tabs: the URL to open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// For `Page` tabs: markdown content rendered inside the panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default = "default_true")]
    pub visible: bool,
}

fn default_true() -> bool {
    true
}

/// Per-surface prompt overrides. `None` on any surface = its built-in
/// default prompt. Surfaces: Ask answers, Interact (document analyst),
/// Draft (drafting assistant), Research (planner + adjudicator), and
/// Agents (standing instructions injected into every workflow run).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Prompts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interact: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub research_frame: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub research_adjudicate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// One of naive | local | global | hybrid | mix | bypass.
    pub default_mode: String,
    /// Legacy single-prompt field (the Ask prompt) — migrated into
    /// `prompts.ask` on load and no longer written by the panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub prompts: Prompts,
    /// LLM model id override (hot-swapped); `None` = deployment default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_model: Option<String>,
    /// Embedding model id override — applied at boot; changing it
    /// requires re-indexing the corpus (vectors are not interchangeable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
    /// Per-run token cap for sub-agent orchestration runs (admin knob;
    /// `None` = the built-in default of 100,000 tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration_run_cap_tokens: Option<u64>,
    #[serde(default)]
    pub brand: Brand,
    #[serde(default)]
    pub tabs: Vec<UiTab>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_mode: "mix".to_string(),
            orchestration_run_cap_tokens: None,
            system_prompt: None,
            prompts: Prompts::default(),
            llm_model: None,
            embedding_model: None,
            brand: Brand::default(),
            tabs: Vec::new(),
        }
    }
}

pub const QUERY_MODES: [&str; 6] = ["naive", "local", "global", "hybrid", "mix", "bypass"];

/// Settings update failure: validation (400) vs storage (500).
/// The route must not report a DB/file failure as a bad request.
#[derive(Debug)]
pub enum UpdateError {
    Invalid(String),
    Storage(String),
}

pub struct SettingsStore {
    path: PathBuf,
    inner: RwLock<Settings>,
    /// Postgres writer (RDS). Attached by main.rs; when present,
    /// `update()` writes through to Postgres and stops touching
    /// the JSON file.
    db: std::sync::OnceLock<crate::db::DbWriterHandle>,
}

impl SettingsStore {
    pub fn load(path: PathBuf) -> Self {
        let mut settings: Settings = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        // Migrate the legacy single system prompt into the Ask slot.
        if settings.prompts.ask.is_none() && settings.system_prompt.is_some() {
            settings.prompts.ask = settings.system_prompt.take();
        }
        Self {
            path,
            inner: RwLock::new(settings),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Empty store (no file backing); used with [`Self::restore`]
    /// when the state comes from Postgres.
    pub fn new() -> Self {
        Self {
            path: PathBuf::new(),
            inner: RwLock::new(Settings::default()),
            db: std::sync::OnceLock::new(),
        }
    }

    /// Replace the in-memory state with the row loaded from Postgres.
    pub fn restore(&self, settings: Settings) {
        let mut settings = settings;
        // Migrate the legacy single system prompt into the Ask slot
        // (same rule `load` applies to the JSON file).
        if settings.prompts.ask.is_none() && settings.system_prompt.is_some() {
            settings.prompts.ask = settings.system_prompt.take();
        }
        *self.inner.write().unwrap() = settings;
    }

    /// Attach the Postgres writer; after this, `update()` writes
    /// through to Postgres and stops touching the JSON file.
    pub fn attach_db(&self, handle: crate::db::DbWriterHandle) {
        let _ = self.db.set(handle);
    }

    fn persist(&self, write: crate::db::DbWrite) -> Result<(), String> {
        match self.db.get() {
            Some(h) => h.write_critical_sync(write),
            None => Ok(()),
        }
    }

    pub fn get(&self) -> Settings {
        self.inner.read().unwrap().clone()
    }

    pub fn update(&self, settings: Settings) -> Result<Settings, UpdateError> {
        if !QUERY_MODES.contains(&settings.default_mode.as_str()) {
            return Err(UpdateError::Invalid(format!(
                "unknown query mode: {}",
                settings.default_mode
            )));
        }
        if settings.brand.product_name.trim().is_empty() {
            return Err(UpdateError::Invalid("product name cannot be empty".to_string()));
        }
        for tab in &settings.tabs {
            if tab.label.trim().is_empty() {
                return Err(UpdateError::Invalid("every tab needs a label".to_string()));
            }
            match tab.kind {
                TabKind::Link if tab.url.as_deref().unwrap_or("").trim().is_empty() => {
                    return Err(UpdateError::Invalid(format!(
                        "link tab '{}' needs a URL",
                        tab.label
                    )));
                }
                TabKind::Page if tab.content.as_deref().unwrap_or("").trim().is_empty() => {
                    return Err(UpdateError::Invalid(format!(
                        "page tab '{}' needs content",
                        tab.label
                    )));
                }
                _ => {}
            }
        }
        // Lock held across the ack (C2 settings order): concurrent
        // updates persist and apply in lock order, never crossed.
        let mut inner = self.inner.write().unwrap();
        if self.db.get().is_some() {
            self.persist(crate::db_sql::upsert_settings(&settings))
                .map_err(UpdateError::Storage)?;
        } else if !self.path.as_os_str().is_empty() {
            let text = serde_json::to_string_pretty(&settings)
                .map_err(|e| UpdateError::Storage(e.to_string()))?;
            let tmp = self.path.with_extension("json.tmp");
            std::fs::write(&tmp, text).map_err(|e| UpdateError::Storage(e.to_string()))?;
            std::fs::rename(&tmp, &self.path)
                .map_err(|e| UpdateError::Storage(e.to_string()))?;
        }
        *inner = settings.clone();
        Ok(settings)
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_and_storage_errors_are_distinct() {
        let store = SettingsStore::new();
        let mut bad = Settings::default();
        bad.default_mode = "nope".into();
        assert!(matches!(store.update(bad), Err(UpdateError::Invalid(_))));
        // JSON storage failure is Storage (route maps it to 500, not 400).
        let path = std::env::temp_dir().join("no-such-dir-b1b/settings.json");
        let store = SettingsStore::load(path);
        assert!(matches!(store.update(Settings::default()), Err(UpdateError::Storage(_))));
        assert_eq!(store.get().default_mode, "mix");
    }

    #[test]
    fn concurrent_updates_persist_in_lock_order() {
        let store = std::sync::Arc::new(SettingsStore::new());
        let (handle, mut rx) = crate::db::DbWriterHandle::test_pair(8, 8);
        store.attach_db(handle);
        let mut a = Settings::default();
        a.brand.product_name = "A".into();
        let mut b = Settings::default();
        b.brand.product_name = "B".into();
        let s1 = store.clone();
        let t1 = std::thread::spawn(move || s1.update(a));
        let job1 = rx.critical.blocking_recv().expect("first update job");
        let crate::db::CriticalJob::Write { ack: ack1, .. } = job1 else { panic!("write job") };
        let s2 = store.clone();
        let t2 = std::thread::spawn(move || s2.update(b));
        std::thread::sleep(std::time::Duration::from_millis(150));
        let job2 = rx.critical.try_recv().ok();
        assert!(job2.is_none(), "second update must wait for first ack (lock held)");
        let _ = ack1.send(Ok(()));
        t1.join().unwrap().unwrap();
        let job2 = rx.critical.blocking_recv().expect("second update job");
        let crate::db::CriticalJob::Write { ack: ack2, .. } = job2 else { panic!("write job") };
        let _ = ack2.send(Ok(()));
        t2.join().unwrap().unwrap();
        assert_eq!(store.get().brand.product_name, "B");
    }
}
