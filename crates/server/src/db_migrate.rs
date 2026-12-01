//! One-time JSON -> Postgres migration parsing.
//!
//! Pure functions: JSON text in, [`DbWrite`]s + unmapped-row reports
//! out. No DB access, so the mapping is unit-testable without a live
//! database. The `migrate-json-to-pg` binary reads the files, applies
//! the schema, executes these writes, and prints the counts.
//!
//! Every write is an idempotent upsert, so re-running the migration
//! is safe — with one caveat, noted in the binary: run it once,
//! before the server first boots on Postgres. After the server is
//! live on Postgres, the JSON files are stale and re-migrating them
//! would clobber newer rows.

use serde::de::DeserializeOwned;
use serde::Deserialize;

use legal_rag_auth::UserSnapshot;
use legal_rag_rag::{
    citator_v2::StoredV2Edge, graph::Entity, graph::Relation, DocStatusRecord, DocumentInfo,
    TreatmentEdge,
};

use crate::activity::ActivityEvent;
use crate::agent_chat::ChatThread;
use crate::annotations::AnnotationRecord;
use crate::billing::{Payment, PaymentSettings, Subscription, UsagePeriod};
use crate::db::DbWrite;
use crate::db_sql as sql;
use crate::edits::EditRecord;
use crate::golden::{GoldenRule, RunSummary};
use crate::matters::Matter;
use crate::prompts::Prompt;
use crate::runs::RunRecord;
use crate::settings::Settings;
use crate::spaces::Space;

/// One file's parse result.
pub struct ParsedTable {
    pub table: &'static str,
    pub writes: Vec<DbWrite>,
    /// Rows that could not be mapped, as "file[index]: reason".
    pub unmapped: Vec<String>,
    pub rows: usize,
}

impl ParsedTable {
    fn empty(table: &'static str) -> Self {
        Self {
            table,
            writes: Vec::new(),
            unmapped: Vec::new(),
            rows: 0,
        }
    }

    fn file_error(table: &'static str, file: &str, err: String) -> Self {
        let mut out = Self::empty(table);
        out.unmapped.push(format!("{file}: {err}"));
        out
    }
}

/// Parse a JSON array into typed rows, one by one; a bad row is
/// reported (with its index) instead of failing the whole file.
fn parse_array<T: DeserializeOwned>(value: &serde_json::Value, file: &str) -> (Vec<T>, Vec<String>) {
    let mut rows = Vec::new();
    let mut unmapped = Vec::new();
    let Some(arr) = value.as_array() else {
        unmapped.push(format!("{file}: expected a JSON array"));
        return (rows, unmapped);
    };
    for (i, item) in arr.iter().enumerate() {
        match serde_json::from_value::<T>(item.clone()) {
            Ok(r) => rows.push(r),
            Err(e) => unmapped.push(format!("{file}[{i}]: {e}")),
        }
    }
    (rows, unmapped)
}

/// Parse a JSON object (string-keyed map) into typed rows.
fn parse_map<T: DeserializeOwned>(value: &serde_json::Value, file: &str) -> (Vec<T>, Vec<String>) {
    let mut rows = Vec::new();
    let mut unmapped = Vec::new();
    let Some(obj) = value.as_object() else {
        unmapped.push(format!("{file}: expected a JSON object"));
        return (rows, unmapped);
    };
    for (key, item) in obj {
        match serde_json::from_value::<T>(item.clone()) {
            Ok(r) => rows.push(r),
            Err(e) => unmapped.push(format!("{file}[{key}]: {e}")),
        }
    }
    (rows, unmapped)
}

fn parse_file_value(text: &str, table: &'static str, file: &str) -> Result<serde_json::Value, ParsedTable> {
    serde_json::from_str(text).map_err(|e| ParsedTable::file_error(table, file, e.to_string()))
}

#[derive(Deserialize)]
struct ThreadsFile {
    #[serde(default)]
    threads: Vec<ChatThread>,
}

#[derive(Deserialize)]
struct RunsFile {
    #[serde(default)]
    runs: Vec<RunRecord>,
}

#[derive(Deserialize)]
struct DocumentsFile {
    #[serde(default)]
    documents: serde_json::Value,
    #[serde(default)]
    status: serde_json::Value,
}

#[derive(Deserialize)]
struct PromptsFile {
    #[serde(default)]
    prompts: Vec<Prompt>,
    #[serde(default)]
    stars: std::collections::HashMap<String, Vec<String>>,
}

#[derive(Deserialize)]
struct AnnotationsFile {
    #[serde(default)]
    records: Vec<AnnotationRecord>,
}

#[derive(Deserialize)]
struct EditsFile {
    #[serde(default)]
    edits: Vec<EditRecord>,
}

#[derive(Deserialize)]
struct GraphFile {
    #[serde(default)]
    entities: Vec<Entity>,
    #[serde(default)]
    relations: Vec<Relation>,
}

#[derive(Deserialize)]
struct GoldenFile {
    #[serde(default)]
    rules: Vec<GoldenRule>,
    #[serde(default)]
    last_run: Option<RunSummary>,
}

pub fn parse_users(text: &str) -> ParsedTable {
    let file = "users.json";
    let value = match parse_file_value(text, "users", file) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (rows, unmapped) = parse_array::<UserSnapshot>(&value, file);
    ParsedTable {
        table: "users",
        rows: rows.len(),
        writes: rows.iter().map(sql::upsert_user).collect(),
        unmapped,
    }
}

pub fn parse_agent_chats(text: &str) -> ParsedTable {
    let file = "agent_chats.json";
    let parsed = match serde_json::from_str::<ThreadsFile>(text) {
        Ok(f) => f,
        Err(e) => return ParsedTable::file_error("agent_chats", file, e.to_string()),
    };
    ParsedTable {
        table: "agent_chats",
        rows: parsed.threads.len(),
        writes: parsed.threads.iter().map(sql::upsert_thread).collect(),
        unmapped: Vec::new(),
    }
}

pub fn parse_agent_runs(text: &str) -> ParsedTable {
    let file = "agent_runs.json";
    let parsed = match serde_json::from_str::<RunsFile>(text) {
        Ok(f) => f,
        Err(e) => return ParsedTable::file_error("agent_runs", file, e.to_string()),
    };
    ParsedTable {
        table: "agent_runs",
        rows: parsed.runs.len(),
        writes: parsed.runs.iter().map(sql::upsert_run).collect(),
        unmapped: Vec::new(),
    }
}

pub fn parse_activity(text: &str) -> ParsedTable {
    let file = "activity.json";
    let value = match parse_file_value(text, "activity", file) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (rows, unmapped) = parse_array::<ActivityEvent>(&value, file);
    ParsedTable {
        table: "activity",
        rows: rows.len(),
        writes: rows.iter().map(sql::insert_event).collect(),
        unmapped,
    }
}

pub fn parse_matters(text: &str) -> ParsedTable {
    let file = "matters.json";
    let value = match parse_file_value(text, "matters", file) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (rows, unmapped) = parse_array::<Matter>(&value, file);
    ParsedTable {
        table: "matters",
        rows: rows.len(),
        writes: rows.iter().map(sql::upsert_matter).collect(),
        unmapped,
    }
}

pub fn parse_documents(text: &str) -> ParsedTable {
    let file = "documents.json";
    let parsed = match serde_json::from_str::<DocumentsFile>(text) {
        Ok(f) => f,
        Err(e) => return ParsedTable::file_error("documents", file, e.to_string()),
    };
    let (docs, mut unmapped) = parse_map::<DocumentInfo>(&parsed.documents, file);
    let (status, unmapped2) = parse_map::<DocStatusRecord>(&parsed.status, file);
    unmapped.extend(unmapped2);
    let mut writes: Vec<DbWrite> = docs.iter().map(sql::upsert_document).collect();
    writes.extend(status.iter().map(sql::upsert_doc_status));
    ParsedTable {
        table: "documents",
        rows: docs.len() + status.len(),
        writes,
        unmapped,
    }
}

pub fn parse_settings(text: &str) -> ParsedTable {
    let file = "settings.json";
    match serde_json::from_str::<Settings>(text) {
        Ok(s) => ParsedTable {
            table: "settings",
            rows: 1,
            writes: vec![sql::upsert_settings(&s)],
            unmapped: Vec::new(),
        },
        Err(e) => ParsedTable::file_error("settings", file, e.to_string()),
    }
}

pub fn parse_prompts(text: &str) -> ParsedTable {
    let file = "prompts.json";
    let parsed = match serde_json::from_str::<PromptsFile>(text) {
        Ok(f) => f,
        Err(e) => return ParsedTable::file_error("prompts", file, e.to_string()),
    };
    let mut writes: Vec<DbWrite> = parsed.prompts.iter().map(sql::upsert_prompt).collect();
    let mut rows = parsed.prompts.len();
    for (user, ids) in &parsed.stars {
        for id in ids {
            writes.push(sql::insert_star(user, id));
            rows += 1;
        }
    }
    ParsedTable {
        table: "prompts",
        rows,
        writes,
        unmapped: Vec::new(),
    }
}

pub fn parse_spaces(text: &str) -> ParsedTable {
    let file = "spaces.json";
    let value = match parse_file_value(text, "spaces", file) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (rows, unmapped) = parse_array::<Space>(&value, file);
    ParsedTable {
        table: "spaces",
        rows: rows.len(),
        writes: rows.iter().map(sql::upsert_space).collect(),
        unmapped,
    }
}

pub fn parse_annotations(text: &str) -> ParsedTable {
    let file = "annotations.json";
    let parsed = match serde_json::from_str::<AnnotationsFile>(text) {
        Ok(f) => f,
        Err(e) => return ParsedTable::file_error("annotations", file, e.to_string()),
    };
    ParsedTable {
        table: "annotations",
        rows: parsed.records.len(),
        writes: parsed.records.iter().map(sql::upsert_annotation).collect(),
        unmapped: Vec::new(),
    }
}

pub fn parse_billing(text: &str) -> ParsedTable {
    let file = "billing.json";
    let value = match parse_file_value(text, "billing", file) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let mut writes = Vec::new();
    let mut unmapped = Vec::new();
    let mut rows = 0usize;
    if let Some(subs) = value.get("subscriptions") {
        let (parsed, u) = parse_map::<Subscription>(subs, file);
        unmapped.extend(u);
        rows += parsed.len();
        writes.extend(parsed.iter().map(sql::upsert_subscription));
    }
    if let Some(usage) = value.get("usage") {
        let Some(obj) = usage.as_object() else {
            unmapped.push(format!("{file}: usage is not an object"));
            return ParsedTable {
                table: "billing",
                rows,
                writes,
                unmapped,
            };
        };
        for (user_id, item) in obj {
            match serde_json::from_value::<UsagePeriod>(item.clone()) {
                Ok(u) => {
                    rows += 1;
                    writes.push(sql::upsert_usage(user_id, &u));
                }
                Err(e) => unmapped.push(format!("{file}[usage.{user_id}]: {e}")),
            }
        }
    }
    if let Some(payments) = value.get("payments") {
        let (parsed, u) = parse_array::<Payment>(payments, file);
        unmapped.extend(u);
        rows += parsed.len();
        writes.extend(parsed.iter().map(sql::upsert_payment));
    }
    if let Some(settings) = value.get("settings") {
        match serde_json::from_value::<PaymentSettings>(settings.clone()) {
            Ok(s) => {
                rows += 1;
                writes.push(sql::upsert_billing_settings(&s));
            }
            Err(e) => unmapped.push(format!("{file}[settings]: {e}")),
        }
    }
    ParsedTable {
        table: "billing",
        rows,
        writes,
        unmapped,
    }
}

pub fn parse_document_edits(text: &str) -> ParsedTable {
    let file = "document_edits.json";
    let parsed = match serde_json::from_str::<EditsFile>(text) {
        Ok(f) => f,
        Err(e) => return ParsedTable::file_error("document_edits", file, e.to_string()),
    };
    ParsedTable {
        table: "document_edits",
        rows: parsed.edits.len(),
        writes: parsed.edits.iter().map(sql::upsert_edit).collect(),
        unmapped: Vec::new(),
    }
}

pub fn parse_graph(text: &str) -> ParsedTable {
    let file = "graph.json";
    let parsed = match serde_json::from_str::<GraphFile>(text) {
        Ok(f) => f,
        Err(e) => return ParsedTable::file_error("graph", file, e.to_string()),
    };
    let mut writes: Vec<DbWrite> = parsed.entities.iter().map(sql::upsert_entity).collect();
    writes.extend(parsed.relations.iter().map(sql::upsert_relation));
    ParsedTable {
        table: "graph",
        rows: parsed.entities.len() + parsed.relations.len(),
        writes,
        unmapped: Vec::new(),
    }
}

pub fn parse_citator(text: &str) -> ParsedTable {
    let file = "citator.json";
    let value = match parse_file_value(text, "citator", file) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (rows, unmapped) = parse_array::<TreatmentEdge>(&value, file);
    ParsedTable {
        table: "citator",
        rows: rows.len(),
        writes: rows.iter().map(sql::upsert_citator_edge).collect(),
        unmapped,
    }
}

pub fn parse_citator_v2(text: &str) -> ParsedTable {
    let file = "citator_v2.json";
    let value = match parse_file_value(text, "citator_v2", file) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let (rows, unmapped) = parse_array::<StoredV2Edge>(&value, file);
    ParsedTable {
        table: "citator_v2",
        rows: rows.len(),
        writes: rows.iter().map(sql::upsert_citator_v2_edge).collect(),
        unmapped,
    }
}

pub fn parse_golden(text: &str) -> ParsedTable {
    let file = "golden.json";
    let parsed = match serde_json::from_str::<GoldenFile>(text) {
        Ok(f) => f,
        Err(e) => return ParsedTable::file_error("golden", file, e.to_string()),
    };
    let mut writes: Vec<DbWrite> = parsed.rules.iter().map(sql::upsert_rule).collect();
    let mut rows = parsed.rules.len();
    if let Some(last) = &parsed.last_run {
        writes.push(sql::upsert_last_run(last));
        rows += 1;
    }
    ParsedTable {
        table: "golden",
        rows,
        writes,
        unmapped: Vec::new(),
    }
}

/// (file name, parser) in migration order. The binary iterates this.
pub const MIGRATION_FILES: &[(&str, fn(&str) -> ParsedTable)] = &[
    ("users.json", parse_users),
    ("agent_chats.json", parse_agent_chats),
    ("agent_runs.json", parse_agent_runs),
    ("activity.json", parse_activity),
    ("matters.json", parse_matters),
    ("documents.json", parse_documents),
    ("settings.json", parse_settings),
    ("prompts.json", parse_prompts),
    ("spaces.json", parse_spaces),
    ("annotations.json", parse_annotations),
    ("billing.json", parse_billing),
    ("document_edits.json", parse_document_edits),
    ("graph.json", parse_graph),
    ("citator.json", parse_citator),
    ("citator_v2.json", parse_citator_v2),
    ("golden.json", parse_golden),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_real_data_dir() {
        // The data dir lives at the workspace root, not in this crate.
        // It is gitignored runtime data: present on the dev VM and the
        // backend box, absent on a fresh CI checkout. Validate it
        // strictly when present; skip (loudly) when it is not there.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        if !dir.is_dir() {
            eprintln!("skipping parses_the_real_data_dir: {} not present", dir.display());
            return;
        }
        let mut total_rows = 0usize;
        let mut total_unmapped = 0usize;
        for (file, parse) in MIGRATION_FILES {
            let path = dir.join(file);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
            let parsed = parse(&text);
            assert!(
                parsed.unmapped.is_empty(),
                "{} has unmapped rows: {:?}",
                file,
                parsed.unmapped
            );
            assert!(
                !parsed.writes.is_empty() || parsed.rows == 0,
                "{file}: rows without writes"
            );
            total_rows += parsed.rows;
            total_unmapped += parsed.unmapped.len();
        }
        // The checked-in data dir is small but non-empty across tables.
        assert!(total_rows > 100, "expected >100 rows, got {total_rows}");
        assert_eq!(total_unmapped, 0);
    }

    #[test]
    fn one_bad_row_does_not_fail_the_file() {
        let text = r#"[{"id":"u-1","email":"a@x.test","password_hash":"h","created_at":"2026-01-01T00:00:00Z","role":"user"},{"id":123}]"#;
        let parsed = parse_users(text);
        assert_eq!(parsed.rows, 1);
        assert_eq!(parsed.writes.len(), 1);
        assert_eq!(parsed.unmapped.len(), 1);
        assert!(parsed.unmapped[0].contains("users.json[1]"));
    }

    #[test]
    fn invalid_json_is_reported_not_panicked() {
        let parsed = parse_users("not json at all");
        assert_eq!(parsed.rows, 0);
        assert_eq!(parsed.unmapped.len(), 1);
    }
}
