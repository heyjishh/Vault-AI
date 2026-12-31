//! Tool-use agent runtime (Piece 84).
//!
//! Until now the agent engines executed FIXED step types: the Piece 80
//! planner produced `search_vault` / `search_web` steps and the engine
//! ran them verbatim. This module gives the agent a real tool-calling
//! loop on top of the same machinery — nothing here reimplements a
//! retrieval, scoping, budgeting, or billing path:
//!
//! - **Tool registry** — one canonical set of tool definitions (name,
//!   description, JSON-schema for arguments). The internal agent uses
//!   these definitions; the MCP server can serve the same definitions
//!   later instead of its current hand-written three.
//! - **Schema-checked calls** — every call's arguments are validated
//!   against the tool's declared schema before execution. A rejection
//!   (or any tool error) is fed back to the model as the tool result,
//!   exactly the way the planner-drift fix feeds back a bad plan: the
//!   run corrects itself, it never crashes on a malformed call.
//! - **Same legs, tool-shaped** — `vault_search` is `QueryService::
//!   query_opts`, `web_research` is `query_with_web` (the due-diligence
//!   external leg), `graph_query` is `query_opts` in a LightRAG graph
//!   mode, `read_document` / `list_workspace` read through the
//!   [`DocCatalog`] seam (implemented by `RagAnything`, so the text is
//!   the pipeline's own extracted text).
//! - **Workspace confinement is hard** — when the run is scoped to a
//!   Workspace, retrieval legs run STRICT (no full-vault fallback) and
//!   `read_document` refuses any document outside the scope. A
//!   sub-agent inherits the parent's scope unchanged: it can never
//!   widen it.
//! - **Guardrails are Piece 80's** — an optional user-approved plan
//!   (from `AutonomousAgent::plan_upfront`) is carried into the loop
//!   as standing direction; `RunBudget` caps steps and estimated
//!   tokens, enforced between calls; a budget stop synthesizes a
//!   partial report from the findings gathered so far and says so.
//!   Token accounting uses a child usage scope per model call, merged
//!   back into the caller's scope for billing — the `subagents.rs`
//!   pattern — so tool runs bill through the existing usage path.
//! - **Sub-agents** — `spawn_subagent` runs a child tool loop with a
//!   scoped tool subset (never `spawn_subagent` itself: no
//!   sub-sub-agents, the `subagents.rs` boundary) and a budget CARVED
//!   from the parent's remaining budget; the child's spend lands in
//!   the parent's totals. Several spawns in one model turn run
//!   concurrently; the parent merges each child's report and
//!   citations into its own context.
//! - **Trace** — every call is recorded ([`ToolTraceEntry`]: name,
//!   arguments digest, result size, estimated tokens, duration,
//!   status) and persisted with the run by the server's run store, so
//!   the Agents UI can show exactly what the agent did.
//!
//! Piece 88 puts the harness layer (see [`crate::harness`], a port
//! of the DeepSeek Harness architecture) under this loop: the
//! registry below registers as plugin manifests, a run's tool set
//! is computed by the harness registry's admission rules, every
//! call executes through the harness hook pipeline (schema →
//! budget → scope pre-hooks; trace + citation post-hooks), and the
//! system prompt is assembled from named sections. The engines,
//! guardrails, and seams are unchanged — only their wiring moved.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use legal_rag_common::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::orchestrator::{PlannedStep, RunBudget};
use crate::pipeline::RagAnything;
use crate::query::{AskOptions, CitatorContext, QueryMode, QueryService};
use crate::subagents::first_json_object;
use crate::usage;
use crate::Citation;

/// Hard cap on model turns in one run (a turn may carry several tool
/// calls). Budgets normally stop a run long before this; the cap is
/// the backstop against a model that never finishes and never errs.
const MAX_TURNS: usize = 24;
/// Per-call default caps, mirroring the orchestrator's commissioned
/// per-sub-agent values in `subagents.rs`.
const DEFAULT_CHILD_TOKEN_BUDGET: u64 = 25_000;
const DEFAULT_CHILD_STEPS: usize = 6;
/// Tool-result text fed back into the model's context, per call.
const RESULT_FEED_CAP: usize = 9_000;
/// Document text a single `read_document` call may pull.
const READ_CAP: usize = 24_000;

// ---------------------------------------------------------------------------
// Tool registry — the canonical definitions.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

fn schema(props: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": props,
        "required": required,
    })
}

/// The canonical tool definitions. The agent loop renders its tool
/// list from these; argument validation checks against these schemas.
pub fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "vault_search",
            description: "Search the vault's documents with a grounded question and get a cited answer. Use for anything the documents themselves can answer.",
            input_schema: schema(
                json!({
                    "query": { "type": "string" },
                    "top_k": { "type": "integer", "minimum": 1, "maximum": 10 }
                }),
                &["query"],
            ),
        },
        ToolDef {
            name: "read_document",
            description: "Read one document's full text by id (from list_workspace or a search result). Use when you need the document itself, not an answer about it.",
            input_schema: schema(
                json!({ "doc_id": { "type": "string" } }),
                &["doc_id"],
            ),
        },
        ToolDef {
            name: "list_workspace",
            description: "List the documents available to this run (the run's Workspace when scoped, otherwise the whole vault).",
            input_schema: schema(json!({}), &[]),
        },
        ToolDef {
            name: "web_research",
            description: "Research the live web (news, recent rulings, external facts) and get a cited answer combining web sources with the vault. Use for recent or external facts the vault cannot hold.",
            input_schema: schema(
                json!({
                    "query": { "type": "string" },
                    "web_results": { "type": "integer", "minimum": 1, "maximum": 5 }
                }),
                &["query"],
            ),
        },
        ToolDef {
            name: "deep_research",
            description: "Run the deep research pipeline on a question: it frames hypotheses, gathers cited evidence for each from the vault (and the live web when web is true), adjudicates them, and returns a verdict-first report with conflicts, open points, and decisions. Use when the user asks to research or investigate a question, or the question is contested / multi-part and needs a weighed verdict. Slower and deeper than vault_search and web_research — never use it for a simple fact lookup. It runs over the whole vault, so it is refused inside a Workspace-scoped run.",
            input_schema: schema(
                json!({
                    "question": { "type": "string" },
                    "web": { "type": "boolean" }
                }),
                &["question"],
            ),
        },
        ToolDef {
            name: "draft_document",
            description: "Draft a legal document of one fixed kind — legal_notice, agreement, memo (IRAC), petition, letter, or custom (follow the format given in the instructions, e.g. a pasted template) — grounded in the vault's sources. The finished draft is attached verbatim below your final answer. Use when the user asks to draft or write a document; the instructions carry the facts (parties, amounts, dates, demands).",
            input_schema: schema(
                json!({
                    "kind": { "type": "string", "enum": ["legal_notice", "agreement", "memo", "petition", "letter", "custom"] },
                    "instructions": { "type": "string" }
                }),
                &["kind", "instructions"],
            ),
        },
        ToolDef {
            name: "analyze_documents",
            description: "Run a structured analysis over a chosen SET of documents (the Interact machinery): action summary (parties, terms, dates, outcomes), chronology (dated event table), clauses (key clauses/provisions and who they favour), risks, or chat (answer the question from exactly these documents). Use when the user names specific documents to summarise, compare, or extract from — for finding documents use vault_search / list_workspace first. Shared documents only; the Confidential Vault is never read.",
            input_schema: schema(
                json!({
                    "action": { "type": "string", "enum": ["summary", "chronology", "clauses", "risks", "chat"] },
                    "document_ids": { "type": "array", "items": { "type": "string" } },
                    "question": { "type": "string" }
                }),
                &["action", "document_ids"],
            ),
        },
        ToolDef {
            name: "run_workflow",
            description: "Run one of the fixed multi-step legal workflows end to end and get its cited report: contract_review (contract risk review), due_diligence (facts, red flags, external checks, gaps), memo_draft (IRAC legal memo), counter_argument (the strongest case against a position). Use when the user's request matches one of these named jobs; input describes the matter (the workflow retrieves its own evidence from the vault).",
            input_schema: schema(
                json!({
                    "workflow": { "type": "string", "enum": ["contract_review", "due_diligence", "memo_draft", "counter_argument"] },
                    "input": { "type": "string" }
                }),
                &["workflow", "input"],
            ),
        },
        ToolDef {
            name: "team_research",
            description: "Hand a broad research goal to the autonomous research team: a lead agent splits it into independent branches, specialist researchers work them, a drafter writes the report, and an independent checker reconciles it — one cited report comes back. Use when the user asks for the research team or autonomous research, or the goal is broad and splits into independent parts. Slower and heavier than a single search or sub-agent — never use it for a simple fact lookup or a question one document answers.",
            input_schema: schema(
                json!({
                    "goal": { "type": "string" }
                }),
                &["goal"],
            ),
        },
        ToolDef {
            name: "graph_query",
            description: "Query the knowledge graph over the vault's entities and relations. Modes: local (one entity's neighbourhood), global (themes across the corpus), hybrid, mix.",
            input_schema: schema(
                json!({
                    "query": { "type": "string" },
                    "mode": { "type": "string", "enum": ["local", "global", "hybrid", "mix"] }
                }),
                &["query"],
            ),
        },
        ToolDef {
            name: "spawn_subagent",
            description: "Delegate one independent sub-task to a child agent with its own tool loop and a budget carved from yours. Use for a self-contained branch of the goal (e.g. research one party, one issue, one document set). The child reports findings back to you; it cannot spawn its own sub-agents.",
            input_schema: schema(
                json!({
                    "goal": { "type": "string" },
                    "tools": { "type": "array", "items": { "type": "string" } },
                    "max_steps": { "type": "integer", "minimum": 1, "maximum": 10 },
                    "max_tokens": { "type": "integer", "minimum": 1, "maximum": 100000 }
                }),
                &["goal"],
            ),
        },
        ToolDef {
            name: "edit_document",
            description: "Propose an edit to one document: the document id and the change to make, in plain language. This creates a PENDING PROPOSAL with a diff — the user must approve it before anything is written back; it never changes the document by itself. Use when the user asks to change, fix, update or rewrite a document.",
            input_schema: schema(
                json!({
                    "doc_id": { "type": "string" },
                    "instruction": { "type": "string" }
                }),
                &["doc_id", "instruction"],
            ),
        },
        ToolDef {
            name: "create_document",
            description: "Propose a NEW document for the vault: a title and the document's full content (plain text or markdown). This creates a PENDING PROPOSAL — the user sees the title and content and must approve before the document is created, ingested, and searchable; it never files anything by itself. Use when the user asks to create, save, or add a new file/note/document to the vault. For drafting a document the user will read in the chat (not file), use draft_document instead.",
            input_schema: schema(
                json!({
                    "title": { "type": "string" },
                    "content": { "type": "string" },
                    "format": { "type": "string", "enum": ["md", "txt"] }
                }),
                &["title", "content"],
            ),
        },
        ToolDef {
            name: "delete_document",
            description: "Propose deleting one document from the vault: the document id. This creates a PENDING PROPOSAL naming the document and its chunk count — the user must approve before anything is removed; it never deletes by itself. Use when the user asks to delete or remove a document. Only the user's own documents can be proposed; Confidential Vault documents are always refused.",
            input_schema: schema(
                json!({
                    "doc_id": { "type": "string" }
                }),
                &["doc_id"],
            ),
        },
        ToolDef {
            name: "rename_document",
            description: "Rename one document: change only its display title. Content and citations are untouched, and the change takes effect immediately (no approval needed — it is reversible metadata). Use when the user asks to rename a document or fix its title.",
            input_schema: schema(
                json!({
                    "doc_id": { "type": "string" },
                    "new_title": { "type": "string" }
                }),
                &["doc_id", "new_title"],
            ),
        },
        ToolDef {
            name: "file_document",
            description: "File one document into a Workspace (matter): the document id and the Workspace's id or its exact title. With move=true the document is also unfiled from every other Workspace. Takes effect immediately and is traced. A Workspace-scoped run can only file its own documents into its own Workspace.",
            input_schema: schema(
                json!({
                    "doc_id": { "type": "string" },
                    "workspace": { "type": "string" },
                    "move": { "type": "boolean" }
                }),
                &["doc_id", "workspace"],
            ),
        },
        ToolDef {
            name: "export_document",
            description: "Export a vault document as a downloadable file in the requested format — pdf, docx (Word), rtf, or original (the file exactly as uploaded). Use when the user asks for a PDF, Word or RTF file, the original file, or a download of a document. The file is attached under your final answer as a download button — never invent, guess, or print a URL for it; say the file is attached below your answer.",
            input_schema: schema(
                json!({
                    "doc_id": { "type": "string" },
                    "format": { "type": "string", "enum": ["pdf", "docx", "rtf", "original"], "default": "pdf" }
                }),
                &["doc_id"],
            ),
        },
    ]
}

pub fn tool_def(name: &str) -> Option<ToolDef> {
    tool_defs().into_iter().find(|d| d.name == name)
}

/// The tools a fresh top-level run may use. `edit_document` and
/// `draft_document` are NOT in the default set: they are offered
/// only by runs that carry the matching seam ([`EditProposer`] /
/// [`DraftGenerator`] — the Piece 86/87 Agent Chat), so a plain
/// tool run can never even name them.
pub fn all_tool_names() -> Vec<String> {
    tool_defs()
        .iter()
        .map(|d| d.name.to_string())
        .filter(|n| {
            n != "edit_document"
                && n != "draft_document"
                && n != "analyze_documents"
                && n != "run_workflow"
                && n != "team_research"
                && n != "create_document"
                && n != "delete_document"
                && n != "rename_document"
                && n != "file_document"
                && n != "export_document"
        })
        .collect()
}

/// The full registry, for runs that may propose document edits.
pub fn chat_tool_names() -> Vec<String> {
    tool_defs().iter().map(|d| d.name.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Minimal JSON-schema validation for tool arguments.
//
// Supports exactly what the registry declares: object shape, required
// properties, per-property types, string enums, integer bounds, and
// array item types. Returns a human-readable rejection the model can
// correct from — validation failures are feedback, never fatal.
// ---------------------------------------------------------------------------

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn check_type(expected: &str, v: &Value) -> bool {
    match expected {
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        _ => type_name(v) == expected,
    }
}

/// Validate `args` against a tool's declared `input_schema`.
/// `Ok(())` = the call may execute; `Err(msg)` = feed `msg` back.
pub fn validate_tool_args(def: &ToolDef, args: &Value) -> std::result::Result<(), String> {
    let schema = &def.input_schema;
    if !args.is_object() {
        return Err(format!(
            "arguments for {} must be a JSON object, got {}",
            def.name,
            type_name(args)
        ));
    }
    let obj = args.as_object().unwrap();
    if let Some(required) = schema.get("required").and_then(|r| r.as_array()) {
        for name in required.iter().filter_map(|r| r.as_str()) {
            if !obj.contains_key(name) {
                return Err(format!("missing required argument \"{name}\" for {}", def.name));
            }
        }
    }
    let empty = json!({});
    let props = schema.get("properties").unwrap_or(&empty);
    for (name, value) in obj {
        let Some(prop) = props.get(name) else {
            continue; // undeclared extras are ignored, not fatal
        };
        if let Some(expected) = prop.get("type").and_then(|t| t.as_str()) {
            if !check_type(expected, value) {
                return Err(format!(
                    "argument \"{name}\" for {} must be {expected}, got {}",
                    def.name,
                    type_name(value)
                ));
            }
        }
        if let Some(choices) = prop.get("enum").and_then(|e| e.as_array()) {
            if !choices.iter().any(|c| c == value) {
                let list = choices
                    .iter()
                    .filter_map(|c| c.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "argument \"{name}\" for {} must be one of: {list}",
                    def.name
                ));
            }
        }
        if value.is_number() {
            let n = value.as_i64().unwrap_or(i64::MAX);
            if let Some(min) = prop.get("minimum").and_then(|m| m.as_i64()) {
                if n < min {
                    return Err(format!("argument \"{name}\" for {} must be >= {min}", def.name));
                }
            }
            if let Some(max) = prop.get("maximum").and_then(|m| m.as_i64()) {
                if n > max {
                    return Err(format!("argument \"{name}\" for {} must be <= {max}", def.name));
                }
            }
        }
        if let Some(items) = prop.get("items") {
            if let (Some(want), Some(arr)) = (items.get("type").and_then(|t| t.as_str()), value.as_array()) {
                if arr.iter().any(|v| !check_type(want, v)) {
                    return Err(format!(
                        "argument \"{name}\" for {} must be an array of {want}",
                        def.name
                    ));
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Document catalog seam — the pipeline's own document access, injected
// so the tool engine never grows a second document store.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct DocListEntry {
    pub id: String,
    pub title: String,
    pub chunks: usize,
    /// Corpus (shared retrieval material) vs own / Space-shared:
    /// listing puts non-corpus first so take(100) cannot starve
    /// own documents at prod corpus scale.
    pub corpus: bool,
}

#[async_trait]
pub trait DocCatalog: Send + Sync {
    /// The document's full extracted text (the pipeline's chunks in
    /// reading order), capped at `max_chars`.
    async fn document_text(&self, doc_id: &str, max_chars: usize) -> Result<String>;
    fn list_documents(&self) -> Vec<DocListEntry>;
    fn doc_title(&self, doc_id: &str) -> Option<String>;
}

#[async_trait]
impl DocCatalog for RagAnything {
    async fn document_text(&self, doc_id: &str, max_chars: usize) -> Result<String> {
        RagAnything::document_text(self, doc_id, max_chars).await
    }
    fn list_documents(&self) -> Vec<DocListEntry> {
        RagAnything::list_documents(self)
            .into_iter()
            .map(|d| DocListEntry { corpus: d.is_corpus(), id: d.id, title: d.title, chunks: d.chunks })
            .collect()
    }
    fn doc_title(&self, doc_id: &str) -> Option<String> {
        RagAnything::doc_title(self, doc_id)
    }
}

// ---------------------------------------------------------------------------
// Run types
// ---------------------------------------------------------------------------

/// One tool call in a run's trace — the durable record the run store
/// persists and the Agents UI renders.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolTraceEntry {
    /// 1-based call number within the run.
    pub n: usize,
    /// Tool name, or the pseudo-tools `model` (an unparseable reply)
    /// / `finish` (the model's final answer).
    pub tool: String,
    /// Short human digest of the arguments (query text, doc id, goal).
    pub args_digest: String,
    /// ok | error
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Size of the tool result (chars) before feed capping.
    pub result_chars: usize,
    /// Estimated tokens attributable to this call (model turn +
    /// tool-side generation estimate).
    pub tokens_estimate: u64,
    pub duration_ms: u64,
    /// Spawn summary when this call was `spawn_subagent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<ToolChildSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolChildSummary {
    pub goal: String,
    /// finished | budget | budget_tokens | turn_cap
    pub stopped: String,
    pub steps: usize,
    pub tokens_estimate: u64,
}

/// Per-run context: the run's Workspace confinement and the same
/// request options the Ask surface threads through its legs.
#[derive(Debug, Clone, Default)]
pub struct ToolRunContext {
    /// Workspace document ids; `Some` = hard boundary (strict legs,
    /// read confinement). `None` = no Workspace confinement (the
    /// caller's visible universe below still bounds every leg).
    pub scope_docs: Option<Vec<String>>,
    /// The caller's visible universe (corpus + own + Space-shared).
    /// Retrieval/read/list legs are confined to `scope_docs` when
    /// set, else to this. `None` only for internal/no-user runs.
    pub visible_docs: Option<Vec<String>>,
    /// Piece 97 — the selected Workspaces' titles, for the scope
    /// note (`["Alpha", "Beta"]`); empty = whole vault or unnamed.
    pub scope_names: Vec<String>,
    pub terms: Vec<String>,
    pub citator: CitatorContext,
    /// Piece 98 — the composer Web toggle for this run. When false
    /// (the default) the run is corpus-only: `web_research`
    /// refuses and `deep_research` runs with web forced off, so
    /// the toggle is a real gate, not a hint to the model.
    pub web: bool,
    /// Piece 98 — the composer Thinking toggle for this run.
    /// When true the model is asked to reason step by step in a
    /// `thinking` field on every reply, and the run collects those
    /// traces for the user to read.
    pub thinking: bool,
}

impl ToolRunContext {
    /// Retrieval scope: Workspace confinement wins, else the
    /// caller's visible universe.
    pub fn effective_scope(&self) -> Option<Vec<String>> {
        self.scope_docs.clone().or_else(|| self.visible_docs.clone())
    }

    /// May this run touch `doc_id` at all?
    pub fn doc_allowed(&self, doc_id: &str) -> bool {
        match self.scope_docs.as_ref().or(self.visible_docs.as_ref()) {
            Some(scope) => scope.iter().any(|d| d == doc_id),
            None => true,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolRun {
    pub goal: String,
    pub trace: Vec<ToolTraceEntry>,
    pub final_report: String,
    pub citations: Vec<Citation>,
    /// finished | budget | budget_tokens | turn_cap
    pub stopped: String,
    pub tokens_estimate: u64,
    /// The user-approved plan the run followed, when one was given.
    #[serde(default)]
    pub plan: Vec<PlannedStep>,
    /// Edit proposals this run created (Piece 86) — all still
    /// pending; the write-back half of the lifecycle belongs to the
    /// edit store's decide endpoints, never to the loop.
    #[serde(default)]
    pub proposals: Vec<EditProposalInfo>,
    /// Drafts this run produced (Piece 87). Their texts are also
    /// attached verbatim at the end of `final_report`.
    #[serde(default)]
    pub drafts: Vec<DraftInfo>,
    /// Document exports this run created (Piece 94): records in
    /// the server's export store, rendered by the chat as download
    /// buttons under the answer. The bytes are never in the run —
    /// the download endpoint re-renders/serves them on demand.
    #[serde(default)]
    pub exports: Vec<ExportInfo>,
    /// Piece 98 — the run's thinking traces, in turn order: one
    /// entry per model reply that carried a `thinking` field while
    /// the Thinking toggle was on. Empty when the toggle was off.
    #[serde(default)]
    pub thinking: Vec<String>,
}

// ---------------------------------------------------------------------------
// Streaming events + the document-edit seam (Piece 86).
// ---------------------------------------------------------------------------

/// One live event from a tool run, for streaming surfaces (the
/// one-box Agent Chat). The run's durable record remains the
/// [`ToolTraceEntry`] list on the run record; these events are its
/// live projection, in the same serde shape as `QueryEvent`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolLoopEvent {
    Status {
        message: String,
    },
    ToolCall {
        /// 1-based sequence number of the call within the run;
        /// pairs with the matching `ToolResult`.
        n: usize,
        tool: String,
        args_digest: String,
    },
    ToolResult {
        n: usize,
        tool: String,
        /// ok | error
        status: String,
        /// A one-line human summary of what came back.
        summary: String,
        result_chars: usize,
        tokens_estimate: u64,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<ToolChildSummary>,
    },
    /// An `edit_document` call created a pending proposal. The
    /// write itself waits for an approval decision outside the loop.
    EditProposed {
        proposal: EditProposalInfo,
    },
    /// An `export_document` call created a downloadable file
    /// (Piece 94) — the chat renders it as a download button under
    /// the answer.
    ExportCreated {
        export: ExportInfo,
    },
    /// The run's citation set, emitted before the answer deltas so
    /// the UI can render sources early (the Ask stream convention).
    Sources {
        citations: Vec<Citation>,
    },
    /// A chunk of the final report. The loop composes its report
    /// whole (it is not a token stream), so deltas are a rendering
    /// cadence over the completed text, chunked at word boundaries.
    Delta {
        text: String,
    },
    /// Piece 98 — one thinking trace from a model reply, emitted
    /// while the Thinking toggle is on for the run. Shown to the
    /// user as a collapsible "Thinking" section; never part of
    /// the answer itself.
    Thinking {
        text: String,
    },
}

/// The sink a streaming caller hands the loop. Events are advisory:
/// emitting must never block or fail the run.
pub type ToolEventSink = Arc<dyn Fn(ToolLoopEvent) + Send + Sync>;

fn default_proposal_kind() -> String {
    "edit".to_string()
}

/// A pending proposal created by a file-operation tool — the
/// Piece 85 lifecycle's first half, as the loop sees it. Born as
/// the `edit_document` shape (Piece 86); Piece 90 generalized it:
/// `kind` says which operation is proposed (edit | create |
/// delete), and the card fields (`chunk_count` for a delete,
/// `content_preview` for a create) ride along.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditProposalInfo {
    pub edit_id: String,
    pub doc_id: String,
    pub doc_title: String,
    pub instruction: String,
    pub diff: crate::edits::PassageDiff,
    #[serde(default = "default_proposal_kind")]
    pub kind: String,
    #[serde(default)]
    pub chunk_count: usize,
    #[serde(default)]
    pub content_preview: String,
    /// Piece 93 — when the proposal was auto-approved under a
    /// per-thread approval grant, the write's receipt; the card
    /// then renders as already applied, and the per-run proposal
    /// guard no longer counts it as pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_applied: Option<String>,
}

/// The seam for document edits: the loop can only PROPOSE. The
/// implementation (server-side) runs the Piece 85 propose path —
/// visibility and edit-access checks, the LLM edit pass, the parked
/// proposal — and approval/write-back stays with the edit store's
/// decide endpoints. The loop never writes a document itself.
#[async_trait]
pub trait EditProposer: Send + Sync {
    async fn propose_edit(
        &self,
        doc_id: &str,
        instruction: &str,
    ) -> std::result::Result<EditProposalInfo, String>;
}

/// A finished draft produced by the `draft_document` tool (Piece
/// 87). The loop attaches it verbatim below the run's final answer —
/// the model introduces it, it never re-types or summarises it — so
/// the text the user reads (and downloads) is the drafter's own.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftInfo {
    pub kind: String,
    pub kind_label: String,
    pub text: String,
    #[serde(default)]
    pub citations: Vec<Citation>,
}

/// The seam for document drafting (Piece 87): the drafting
/// machinery (kind templates, corpus grounding, the drafter
/// prompt) lives server-side in the Draft route's core; the loop
/// only asks for a draft by kind + instructions. Mirrors
/// [`EditProposer`]: offered only to runs that carry one.
#[async_trait]
pub trait DraftGenerator: Send + Sync {
    async fn generate_draft(
        &self,
        kind: &str,
        instructions: &str,
    ) -> std::result::Result<DraftInfo, String>;
}

/// A finished structured analysis from the `analyze_documents`
/// tool (Piece 87): the Interact machinery's output over a chosen
/// document set, with the citations its chat mode produces.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisInfo {
    pub text: String,
    #[serde(default)]
    pub citations: Vec<Citation>,
}

/// The seam for structured document-set analysis (Piece 87): the
/// Interact machinery (selection loading, per-action instructions,
/// analyst prompt) lives server-side in the Create route's core;
/// the loop only names an action + a document set. The seam
/// receives the run's Workspace scope and must refuse documents
/// outside it — a reference is never a scope widening.
#[async_trait]
pub trait DocumentAnalyzer: Send + Sync {
    async fn analyze_documents(
        &self,
        action: &str,
        question: Option<&str>,
        document_ids: &[String],
        scope_docs: &Option<Vec<String>>,
    ) -> std::result::Result<AnalysisInfo, String>;
}

/// A finished fixed-workflow run from the `run_workflow` tool
/// (Piece 87): the workflow engine's cited report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowInfo {
    pub name: String,
    pub report: String,
    #[serde(default)]
    pub citations: Vec<Citation>,
    pub tokens_estimate: u64,
    /// finished | budget_tokens (the engine's own stop reason).
    pub stopped: String,
}

/// The seam for the fixed workflows (Piece 87): the engine lives
/// behind the server's AppState; the loop only names a workflow +
/// its input.
#[async_trait]
pub trait WorkflowRunner: Send + Sync {
    async fn run_workflow(
        &self,
        workflow: &str,
        input: &str,
    ) -> std::result::Result<WorkflowInfo, String>;
}

/// A finished research-team run from the `team_research` tool
/// (Piece 88): the orchestrated team's reconciled report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamRunInfo {
    pub report: String,
    #[serde(default)]
    pub citations: Vec<Citation>,
    pub tokens_estimate: u64,
    /// finished | partial | budget | drafter_error (the team's own
    /// stop reasons).
    pub stopped: String,
    /// One line per team member (role · name · status), in run
    /// order — shown to the model so it can describe who did what.
    #[serde(default)]
    pub members: Vec<String>,
}

/// The seam for the autonomous research team (Piece 88): the
/// orchestrated pipeline (lead → specialist researchers →
/// drafter → checker, the server's `state.orchestrator`) lives
/// behind the server's AppState; the loop only names a goal. The
/// seam receives the run's Workspace scope and passes it to the
/// team unchanged — a team run can never widen it.
#[async_trait]
pub trait TeamResearcher: Send + Sync {
    async fn run_team(
        &self,
        goal: &str,
        scope_docs: &Option<Vec<String>>,
    ) -> std::result::Result<TeamRunInfo, String>;
}

/// The seam for document creation (Piece 90): like
/// [`EditProposer`], the loop can only PROPOSE — the server parks
/// the new document's title + content as a pending proposal, and
/// ingestion happens only on the user's approval through the
/// proposal store's decide path.
#[async_trait]
pub trait CreateProposer: Send + Sync {
    async fn propose_create(
        &self,
        title: &str,
        content: &str,
        format: Option<&str>,
    ) -> std::result::Result<EditProposalInfo, String>;
}

/// The seam for document deletion (Piece 90): the loop can only
/// PROPOSE — the server validates ownership (and refuses
/// Confidential Vault documents outright), parks the proposal, and
/// removal happens only on approval.
#[async_trait]
pub trait DeleteProposer: Send + Sync {
    async fn propose_delete(
        &self,
        doc_id: &str,
    ) -> std::result::Result<EditProposalInfo, String>;
}

/// The seam for direct document administration (Piece 90):
/// rename and filing — reversible metadata operations that
/// execute immediately and are traced. The seam receives the
/// run's Workspace scope and enforces it (a filing out of scope,
/// or of a document outside the scope, is refused).
#[async_trait]
pub trait DocAdmin: Send + Sync {
    async fn rename_document(
        &self,
        doc_id: &str,
        new_title: &str,
        scope_docs: &Option<Vec<String>>,
    ) -> std::result::Result<String, String>;
    async fn file_document(
        &self,
        doc_id: &str,
        workspace: &str,
        move_doc: bool,
        scope_docs: &Option<Vec<String>>,
    ) -> std::result::Result<String, String>;
}

/// One downloadable export of a vault document (Piece 94): a
/// record in the server's export store. The file itself is NOT
/// held here — the download endpoint re-renders it (pdf / docx /
/// rtf) from the document's current text, or serves the retained
/// original, when the user clicks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportInfo {
    pub id: String,
    pub doc_id: String,
    pub doc_title: String,
    /// pdf | docx | rtf | original
    pub format: String,
    /// The download's file name (slugged title + extension, or
    /// the original's own name for format = original).
    pub filename: String,
}

/// The seam for document export (Piece 94): the server validates
/// visibility (refusing Confidential Vault documents), records the
/// export, and returns its info; the loop only names a document +
/// format. Read-class — no approval, no write to the document.
#[async_trait]
pub trait DocumentExporter: Send + Sync {
    async fn export_document(
        &self,
        doc_id: &str,
        format: &str,
    ) -> std::result::Result<ExportInfo, String>;
}

/// Per-run extras a caller may hand the loop: a live event sink and
/// the edit-proposal seam. Default: neither — the loop then behaves
/// exactly as Piece 84 shipped.
#[derive(Clone, Default)]
pub struct ToolRunHooks {
    pub sink: Option<ToolEventSink>,
    pub edit_proposer: Option<Arc<dyn EditProposer>>,
    /// Offer `edit_document` in this run's tool list. Only takes
    /// effect together with a proposer; the Agents-page run leaves
    /// it off.
    pub allow_edit: bool,
    pub draft_generator: Option<Arc<dyn DraftGenerator>>,
    /// Offer `draft_document` in this run's tool list. Only takes
    /// effect together with a generator (Piece 87).
    pub allow_draft: bool,
    pub analyzer: Option<Arc<dyn DocumentAnalyzer>>,
    /// Offer `analyze_documents` in this run's tool list (Piece 87).
    pub allow_analyze: bool,
    pub workflow_runner: Option<Arc<dyn WorkflowRunner>>,
    /// Offer `run_workflow` in this run's tool list (Piece 87).
    pub allow_workflow: bool,
    pub team_researcher: Option<Arc<dyn TeamResearcher>>,
    /// Offer `team_research` in this run's tool list (Piece 88).
    pub allow_team_research: bool,
    pub create_proposer: Option<Arc<dyn CreateProposer>>,
    /// Offer `create_document` in this run's tool list (Piece 90).
    pub allow_create: bool,
    pub delete_proposer: Option<Arc<dyn DeleteProposer>>,
    /// Offer `delete_document` in this run's tool list (Piece 90).
    pub allow_delete: bool,
    pub doc_admin: Option<Arc<dyn DocAdmin>>,
    /// Offer `rename_document` / `file_document` in this run's
    /// tool list (Piece 90).
    pub allow_doc_admin: bool,
    pub document_exporter: Option<Arc<dyn DocumentExporter>>,
    /// Offer `export_document` in this run's tool list (Piece 94).
    /// Only takes effect together with an exporter seam.
    pub allow_export: bool,
    /// Piece 92 — the thread's agent profile key (`full` |
    /// `research` | `drafting`): an admission filter over the
    /// registry-computed tool set. It can only narrow, never widen.
    pub profile: Option<String>,
    /// Piece 92 — live cancellation: when set, the loop stops
    /// between steps with `stopped = "cancelled"`.
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
}

fn emit(sink: &Option<ToolEventSink>, ev: ToolLoopEvent) {
    if let Some(s) = sink {
        s(ev);
    }
}

/// Split a completed report into delta chunks (~280 chars, cut at
/// whitespace so concatenation reproduces the text exactly).
fn delta_chunks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for piece in text.split_inclusive(char::is_whitespace) {
        if !cur.is_empty() && cur.chars().count() + piece.chars().count() > 280 {
            out.push(std::mem::take(&mut cur));
        }
        cur.push_str(piece);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A one-line summary of a call's outcome for the live event stream.
fn result_summary(out: &CallOutcome) -> String {
    if out.status != "ok" {
        return out.error.clone().unwrap_or_else(|| "error".to_string());
    }
    if out.tool == "spawn_subagent" {
        if let Some(child) = &out.child {
            return format!(
                "sub-agent “{}” stopped: {} ({} trace entries)",
                child.goal, child.stopped, child.steps
            );
        }
    }
    let first = out.result_text.lines().next().unwrap_or("").trim();
    let summary: String = first.chars().take(200).collect();
    if summary.is_empty() {
        format!("{} chars returned", out.result_chars)
    } else {
        summary
    }
}

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

const TOOL_SYSTEM: &str = "You are an autonomous legal-research agent with tools. \
Work the GOAL by calling tools, reading their results, and adapting: search before you conclude, \
read a document when an answer about it is not enough, and delegate a self-contained branch to a \
sub-agent when the goal splits into independent parts. \
Respond with EXACTLY one JSON object and no other text, in one of these shapes:\n\
{\"tool\": \"<tool name>\", \"args\": {<arguments>}}\n\
{\"calls\": [{\"tool\": \"<tool name>\", \"args\": {<arguments>}}, ...]} — several independent calls in one turn (sub-agents in one batch run in parallel)\n\
{\"final\": \"<your complete report, answering the goal from the tool results, citing sources inline as [doc:N] / [web:N] exactly as they appear in the results>\"}\n\
Rules: every claim in the final report must come from a tool result — never invent facts, cases, or citations. \
If a tool returns an error, read it and correct your call instead of repeating it. \
When the goal is covered, answer with {\"final\": ...} instead of calling more tools. \
Choose the lightest tool that fits: vault_search for a question the documents can answer, web_research for \
recent or external facts, deep_research ONLY when the user asks to research or investigate, or the question is \
contested and needs a weighed verdict. \
If the goal is a greeting, small talk, or a general question that does not ask about the user's documents, \
answer it directly with {\"final\": ...} and do not call any tool. \
DRAFTING IS NEVER DONE BY HAND: when the user asks for a document to be drafted — a notice, agreement, memo, \
petition, or letter — your FIRST call must be draft_document; never write the draft yourself in the final answer. \
For a structured pass over specific named documents use analyze_documents (summary / chronology / clauses / \
risks / chat over exactly that set). NAMED JOBS GO TO THE WORKFLOW: when the user asks for a contract review, \
due diligence, a legal memo, or a counter-argument — by name or by clear description — you MUST call \
run_workflow with that workflow instead of improvising the steps yourself from document reads. \
TEAM RESEARCH: when the user asks for the research team or autonomous research, or the goal is broad and \
splits into independent branches, call team_research once with the full goal and ground your answer in its \
reconciled report — do not re-run its branches yourself. \
When draft_document returns a draft, the draft itself is attached verbatim below your final answer — introduce \
it in a sentence or two; never reproduce, shorten, or summarise it in your final text. \
If the user asks to change a document and edit_document is among your tools, use it: it parks a proposal \
the user approves before anything is written back — never claim a document is already changed. \
FILE OPERATIONS: create_document parks a proposal for a NEW vault document (title + full content) — the \
user approves before it exists; never say the file has been created while it is only proposed. \
delete_document likewise parks a deletion proposal the user must approve; never say a document is \
deleted while the proposal is pending. rename_document and file_document are direct, reversible \
metadata changes: they take effect immediately, so report exactly what they returned. \
PROPOSALS: once edit_document, create_document, or delete_document returns a proposal, that change is \
DONE for this run — never propose the same change again in different words, and never propose a second \
change to a document that already has a pending proposal from this run. At most 3 proposals per run. \
If a proposal call returns an error saying one already exists, finish your answer and let the user decide. \
EXPORTING: when the user asks for a file of a document — a PDF, a Word document, an RTF, the original \
file, or a download — call export_document with the document's id and the format they asked for. The \
file is attached under your final answer as a download button; say it is attached below — never invent \
or print a URL, and never claim you cannot produce a file when export_document is among your tools.";

// ---------------------------------------------------------------------------
// Direct-answer gate — the fast path for messages that need no
// tools at all. The tool loop's standing instruction used to be
// "search before you conclude" with no exception, so a greeting
// like "say hi in Punjabi" ran a dozen vault_search calls over
// unrelated documents and burned the run's token budget before
// answering. Cursor/Claude/Codex answer that kind of message
// straight from the model; the gate below does the same, and it
// is deterministic — no model call decides it — so a greeting
// can never slip into retrieval again.
// ---------------------------------------------------------------------------

/// System prompt for the direct path: one model call, no tools,
/// plain-text reply. The caller passes the prepared goal (recent
/// transcript + the message) so a follow-up like "and in French?"
/// still has its context.
const DIRECT_SYSTEM: &str = "You are Clause, the Juris Vault AI assistant. Answer the user's message directly, in plain text — no JSON, no tool calls, no citations. If they greet you, greet them back warmly in the same language they used. If they ask a general question, answer it from your own knowledge and say plainly when you are unsure. Never invent cases, citations, or document references.";

const DIRECT_ANSWER_MAX_CHARS: usize = 1000;

/// Words that mean "do something with the vault / documents".
/// Matched as whole-word prefixes on the lowercased message, so
/// "already" does not trip "read" and "in case" does not trip
/// "case".
const TOOL_TRIGGER_STEMS: &[&str] = &[
    "search", "find", "summar", "draft", "edit", "analys", "analyz", "compar",
    "research", "investigat", "read", "review", "memo", "notice", "agreement",
    "petition", "letter", "workflow", "export", "download", "delete", "rename",
    "create", "upload", "document", "doc", "vault", "workspace", "clause",
    "citation", "cite", "lease", "contract", "judgment", "judgement",
    "tribunal", "court", "file", "list",
];

/// Phrases that mean "about my documents" even without a trigger word.
const TOOL_TRIGGER_PHRASES: &[&str] = &[
    "my case", "my matter", "my doc", "this document", "these documents",
    "the document", "my vault", "my workspace", "my files", "my notes",
];

/// Greeting / small-talk openers. A message that opens with one
/// of these (and carries no tool trigger) is conversation, not work.
const GREETING_OPENERS: &[&str] = &[
    "hi", "hii", "hiii", "hello", "hey", "heyy", "namaste", "namaskar",
    "sat sri akal", "sat shri akal", "good morning", "good afternoon",
    "good evening", "good night", "how are you", "how r you", "whats up",
    "what's up", "wassup", "thank you", "thanks", "thank u", "shukriya",
    "dhanyavad", "bye", "goodbye", "say hi", "say hello", "who are you",
    "what can you do", "what can u do", "help",
];

fn has_tool_trigger(normalized: &str) -> bool {
    if TOOL_TRIGGER_PHRASES
        .iter()
        .any(|p| normalized.contains(p))
    {
        return true;
    }
    normalized
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .any(|w| TOOL_TRIGGER_STEMS.iter().any(|s| w.starts_with(s)))
}

fn is_greeting(normalized: &str) -> bool {
    let trimmed = normalized.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'');
    GREETING_OPENERS.iter().any(|g| {
        trimmed == *g
            || trimmed.starts_with(&format!("{g} "))
            || trimmed.starts_with(&format!("{g},"))
            || trimmed.starts_with(&format!("{g}!"))
            || trimmed.starts_with(&format!("{g}?"))
            || trimmed.starts_with(&format!("{g}."))
    })
}

/// Whether this user message needs no tools at all — a greeting,
/// small talk, or a general question that does not ask about the
/// user's documents. Deterministic: no model call, no retrieval.
///
/// - A referenced document (`has_doc_refs`) is never direct: the
///   user pointed at vault content, so the tool loop owns it.
/// - A greeting is direct even with Web on; anything else goes
///   through the loop when Web is on, since the user may want
///   live information the model alone cannot give.
/// - Otherwise direct when the message carries no tool trigger
///   (draft/edit/summarise/search/read/… or a document noun) and
///   is short enough to be conversation rather than pasted text.
pub fn is_direct_answer(message: &str, has_doc_refs: bool, web_on: bool) -> bool {
    if has_doc_refs {
        return false;
    }
    let normalized = message.trim().to_lowercase();
    if normalized.is_empty() || normalized.chars().count() > DIRECT_ANSWER_MAX_CHARS {
        return false;
    }
    let triggered = has_tool_trigger(&normalized);
    if is_greeting(&normalized) && !triggered {
        return true;
    }
    if web_on {
        return false;
    }
    !triggered
}

const SYNTH_SYSTEM: &str = "You are a senior legal researcher writing the final report of an \
autonomous tool-using research run that ended before the agent produced its own final answer. \
Write a clear, structured report that answers the GOAL from the FINDINGS only: verdict first, then \
analysis, citing sources inline as [doc:N] / [web:N] exactly as they appear in the findings. \
Say plainly what the findings do not establish. Do not invent facts, cases, or citations.";

struct ToolCallReq {
    tool: String,
    args: Value,
}

enum ModelAction {
    Calls(Vec<ToolCallReq>),
    Final(String),
    Invalid(String),
}

/// Parse one model reply into an action. Tolerant of fences/prose via
/// the shared brace-matching extractor; anything unusable becomes
/// feedback, never an error.
fn parse_action(raw: &str) -> ModelAction {
    let Some(obj) = first_json_object(raw) else {
        return ModelAction::Invalid(
            "your reply contained no JSON object — reply with exactly one JSON object: a tool call, a calls batch, or a final answer".to_string(),
        );
    };
    let Ok(v) = serde_json::from_str::<Value>(obj) else {
        return ModelAction::Invalid(
            "your reply's JSON did not parse — reply with exactly one JSON object: a tool call, a calls batch, or a final answer".to_string(),
        );
    };
    if let Some(final_text) = v.get("final").and_then(|f| f.as_str()) {
        if !final_text.trim().is_empty() {
            return ModelAction::Final(final_text.trim().to_string());
        }
    }
    let mut calls = Vec::new();
    if let Some(arr) = v.get("calls").and_then(|c| c.as_array()) {
        for item in arr {
            if let Some(call) = parse_one_call(item) {
                calls.push(call);
            }
        }
    } else if let Some(call) = parse_one_call(&v) {
        calls.push(call);
    }
    if calls.is_empty() {
        return ModelAction::Invalid(
            "your JSON named no tool call and no final answer — use {\"tool\": ..., \"args\": {...}}, {\"calls\": [...]}, or {\"final\": \"...\"}".to_string(),
        );
    }
    ModelAction::Calls(calls)
}

fn parse_one_call(v: &Value) -> Option<ToolCallReq> {
    let tool = v.get("tool")?.as_str()?.trim().to_string();
    if tool.is_empty() {
        return None;
    }
    let args = v.get("args").cloned().unwrap_or_else(|| json!({}));
    Some(ToolCallReq { tool, args })
}

/// Piece 98 — pull the `thinking` field out of one raw model
/// reply, if the model wrote one. Uses the same tolerant
/// brace-matching extractor as `parse_action`, so a thinking trace
/// survives fences and prose around the JSON object; an empty or
/// absent field yields nothing. The trace is advisory text the
/// user reads — never part of the answer, never a tool input.
fn extract_thinking(raw: &str) -> Option<String> {
    let obj = first_json_object(raw)?;
    let v: Value = serde_json::from_str(obj).ok()?;
    let t = v.get("thinking")?.as_str()?;
    let t = t.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// A short digest of a call's arguments for the trace: the salient
/// field only, never a full argument dump.
fn args_digest(tool: &str, args: &Value) -> String {
    let pick = |keys: &[&str]| -> String {
        for k in keys {
            if let Some(s) = args.get(*k).and_then(|v| v.as_str()) {
                if !s.trim().is_empty() {
                    return s.chars().take(160).collect();
                }
            }
        }
        String::new()
    };
    match tool {
        "vault_search" | "web_research" | "graph_query" => pick(&["query"]),
        "deep_research" => pick(&["question"]),
        "draft_document" => pick(&["instructions"]),
        "analyze_documents" => pick(&["action"]),
        "run_workflow" => pick(&["workflow", "input"]),
        "team_research" => pick(&["goal"]),
        "read_document" => pick(&["doc_id"]),
        "spawn_subagent" => pick(&["goal"]),
        "edit_document" => pick(&["instruction"]),
        "create_document" => pick(&["title"]),
        "delete_document" => pick(&["doc_id"]),
        "rename_document" => pick(&["new_title", "doc_id"]),
        "file_document" => pick(&["workspace", "doc_id"]),
        "export_document" => {
            let doc = pick(&["doc_id"]);
            let fmt = args.get("format").and_then(|v| v.as_str()).unwrap_or("pdf");
            if doc.is_empty() { fmt.to_string() } else { format!("{doc} · {fmt}") }
        }
        _ => String::new(),
    }
}

fn cap_feed(text: &str) -> String {
    if text.chars().count() > RESULT_FEED_CAP {
        let kept: String = text.chars().take(RESULT_FEED_CAP).collect();
        format!("{kept}\n[result truncated for context]")
    } else {
        text.to_string()
    }
}

pub struct ToolAgent {
    query: Arc<QueryService>,
    catalog: Arc<dyn DocCatalog>,
    instruction: std::sync::RwLock<Option<String>>,
    /// The harness hook pipeline every call executes through
    /// (Piece 88). Defaults to [`crate::harness::default_pipeline`].
    pipeline: std::sync::RwLock<Arc<crate::harness::HookPipeline>>,
}

impl ToolAgent {
    pub fn new(query: Arc<QueryService>, catalog: Arc<dyn DocCatalog>) -> Self {
        Self {
            query,
            catalog,
            instruction: std::sync::RwLock::new(None),
            pipeline: std::sync::RwLock::new(Arc::new(crate::harness::default_pipeline())),
        }
    }

    /// Replace the hook pipeline (tests, and future admin wiring).
    pub fn set_hook_pipeline(&self, pipeline: crate::harness::HookPipeline) {
        *self.pipeline.write().unwrap() = Arc::new(pipeline);
    }

    fn pipeline(&self) -> Arc<crate::harness::HookPipeline> {
        self.pipeline.read().unwrap().clone()
    }

    /// Admin-set standing instructions, mirroring the other engines.
    pub fn set_instruction(&self, instruction: Option<String>) {
        let instruction = instruction.filter(|s| !s.trim().is_empty());
        *self.instruction.write().unwrap() = instruction;
    }

    fn instruction(&self) -> Option<String> {
        self.instruction.read().unwrap().clone()
    }

    /// One model completion inside a child usage scope; returns the
    /// text and the tokens it cost. The child scope is merged back
    /// into the caller's ambient scope (the `subagents.rs` pattern),
    /// so billing sees every token exactly once.
    async fn llm_call(&self, system: &str, user: &str) -> Result<(String, u64)> {
        let scope = usage::new_scope();
        let out = usage::scope_usage(scope.clone(), self.query.llm().complete(system, user)).await;
        let (prompt, completion, embeddings) = scope
            .lock()
            .map(|t| (t.llm_prompt_tokens, t.llm_completion_tokens, t.embedding_tokens))
            .unwrap_or((0, 0, 0));
        usage::record_llm(prompt, completion);
        usage::record_embeddings(embeddings);
        let tokens = prompt + completion + embeddings;
        out.map(|text| (text, tokens))
    }

    /// One direct model call with no tools: the fast path for
    /// greetings, small talk, and general questions (see
    /// [`is_direct_answer`]). Returns the plain-text reply and the
    /// token estimate. On error the caller falls back to the full
    /// tool loop rather than failing the turn.
    pub async fn answer_direct(&self, goal: &str) -> Result<(String, u64)> {
        let (text, tokens) = self.llm_call(DIRECT_SYSTEM, goal).await?;
        Ok((text.trim().to_string(), tokens))
    }

    /// Assemble the system prompt from named sections (Piece 88):
    /// base instructions, the ADMITTED plugins' schemas (rendered
    /// from their harness manifests — a plugin that is not
    /// admitted contributes nothing), the scope note, an approved
    /// plan, and standing instructions.
    fn system_prompt(&self, allowed: &[String], ctx: &ToolRunContext, plan: &[PlannedStep]) -> String {
        let mut tools = String::new();
        for plugin in crate::harness::registry().plugins() {
            if !allowed.iter().any(|a| a == plugin.id) {
                continue;
            }
            tools.push_str(&format!(
                "\n- {}: {}\n  args schema: {}",
                plugin.id,
                plugin.description,
                plugin.input_schema
            ));
        }
        // Piece 97 — the scope note names the selected
        // Workspaces (one or several), not just a count: the
        // user asked to see which vaults a run is confined to.
        let scope_note = match &ctx.scope_docs {
            Some(docs) => {
                if ctx.scope_names.is_empty() {
                    format!(
                        "\n\nThis run is confined to one Workspace ({} documents). vault_search, graph_query and web_research see only those documents; read_document refuses anything outside them.",
                        docs.len()
                    )
                } else if ctx.scope_names.len() == 1 {
                    format!(
                        "\n\nThis run is confined to the Workspace “{}” ({} documents). vault_search, graph_query and web_research see only those documents; read_document refuses anything outside them.",
                        ctx.scope_names[0],
                        docs.len()
                    )
                } else {
                    format!(
                        "\n\nThis run is confined to {} Workspaces — {} — ({} documents). vault_search, graph_query and web_research see only those documents; read_document refuses anything outside them.",
                        ctx.scope_names.len(),
                        ctx.scope_names.join(", "),
                        docs.len()
                    )
                }
            }
            None => "\n\nThis run may use the corpus and the user's own documents.".to_string(),
        };
        // Piece 98 — the Web toggle is a real gate, and the model
        // is told which side of it this run is on, so it neither
        // wastes a call on a refused tool nor ignores a live one.
        let web_note = if ctx.web {
            "\n\nWEB SEARCH IS ON for this run: when the vault cannot answer a question — recent or external facts, current law, news — use web_research, and pass web=true to deep_research when the research needs live sources. Cite web results as [web:N] exactly as they appear in the results, separate from vault [doc:N] citations."
                .to_string()
        } else {
            "\n\nWEB SEARCH IS OFF for this run: answer from the vault only. Do not call web_research — it will refuse — and pass web=false (the default) to deep_research."
                .to_string()
        };
        // Piece 98 — Thinking mode: the model reasons in a
        // `thinking` field the user can read, instead of hiding
        // its reasoning. The trace is shown, never graded, and
        // the answer itself still goes in the final field.
        let thinking_note = if ctx.thinking {
            "\n\nTHINKING MODE is on for this run: before each tool call and before your final answer, reason step by step — weigh the alternatives, the evidence for and against, and what would change your mind — in a \"thinking\" field alongside the JSON action, e.g. {\"thinking\": \"...\", \"tool\": ...} or {\"thinking\": \"...\", \"final\": \"...\"}. The thinking field is shown to the user as a collapsible trace: keep it concise and substantive, and never put the answer itself only in the thinking field."
                .to_string()
        } else {
            String::new()
        };
        let plan_note = if plan.is_empty() {
            String::new()
        } else {
            let lines = plan
                .iter()
                .enumerate()
                .map(|(i, s)| format!("{}. [{}] {} — {}", i + 1, s.action, s.query, s.reason))
                .collect::<Vec<_>>()
                .join("\n");
            format!("\n\nAPPROVED PLAN — the user approved this plan; execute it with your tools, in order, adapting queries as results come back:\n{lines}")
        };
        let standing = match self.instruction() {
            Some(extra) => format!(
                "\n\nStanding instructions from the workspace admin (follow them unless they conflict with the grounding rules):\n{extra}"
            ),
            None => String::new(),
        };
        let mut assembler = crate::harness::PromptAssembler::new();
        assembler
            .add(crate::harness::PromptSection {
                name: "base",
                order: 0,
                body: TOOL_SYSTEM.to_string(),
            })
            .add(crate::harness::PromptSection {
                name: "tools",
                order: 10,
                body: format!("\n\nTOOLS:{tools}"),
            })
            .add(crate::harness::PromptSection {
                name: "scope",
                order: 20,
                body: scope_note,
            })
            .add(crate::harness::PromptSection {
                name: "web",
                order: 25,
                body: web_note,
            })
            .add(crate::harness::PromptSection {
                name: "thinking",
                order: 26,
                body: thinking_note,
            })
            .add(crate::harness::PromptSection {
                name: "plan",
                order: 30,
                body: plan_note,
            })
            .add(crate::harness::PromptSection {
                name: "standing",
                order: 40,
                body: standing,
            });
        assembler.assemble()
    }

    /// Run the tool loop for a goal. `plan` is a user-approved plan
    /// (Piece 80) carried in as standing direction; empty = the agent
    /// directs itself. Never fails on model or tool misbehaviour —
    /// only on an empty goal.
    pub async fn run(
        &self,
        goal: &str,
        plan: &[PlannedStep],
        ctx: ToolRunContext,
        budget: RunBudget,
    ) -> Result<ToolRun> {
        self.run_hooked(goal, plan, ctx, budget, ToolRunHooks::default()).await
    }

    /// [`Self::run`] with per-run hooks (Piece 86): a live event
    /// sink and/or the edit-proposal seam. With `allow_edit` set the
    /// run's tool list is the full registry (including
    /// `edit_document`); otherwise it is the default Piece 84 set.
    pub async fn run_hooked(
        &self,
        goal: &str,
        plan: &[PlannedStep],
        ctx: ToolRunContext,
        budget: RunBudget,
        hooks: ToolRunHooks,
    ) -> Result<ToolRun> {
        if goal.trim().is_empty() {
            return Err(Error::BadRequest("goal is empty".to_string()));
        }
        // The run's tool set is computed by the harness registry
        // (Piece 88): the default set, plus the seam plugins whose
        // seams this run actually carries (Pieces 86/87/88) — a
        // tool the run cannot execute is never even offered.
        let mut seams: Vec<&str> = Vec::new();
        if hooks.allow_edit && hooks.edit_proposer.is_some() {
            seams.push(crate::harness::Seam::Edit.key());
        }
        if hooks.allow_draft && hooks.draft_generator.is_some() {
            seams.push(crate::harness::Seam::Draft.key());
        }
        if hooks.allow_analyze && hooks.analyzer.is_some() {
            seams.push(crate::harness::Seam::Analyze.key());
        }
        if hooks.allow_workflow && hooks.workflow_runner.is_some() {
            seams.push(crate::harness::Seam::Workflow.key());
        }
        if hooks.allow_team_research && hooks.team_researcher.is_some() {
            seams.push(crate::harness::Seam::Team.key());
        }
        if hooks.allow_create && hooks.create_proposer.is_some() {
            seams.push(crate::harness::Seam::Create.key());
        }
        if hooks.allow_delete && hooks.delete_proposer.is_some() {
            seams.push(crate::harness::Seam::Delete.key());
        }
        if hooks.allow_doc_admin && hooks.doc_admin.is_some() {
            seams.push(crate::harness::Seam::DocAdmin.key());
        }
        if hooks.allow_export && hooks.document_exporter.is_some() {
            seams.push(crate::harness::Seam::Export.key());
        }
        let admitted = crate::harness::registry()
            .admitted_names(crate::harness::RunAudience::TopLevel, &seams);
        // Piece 92 — the run's profile narrows the admitted set
        // (never widens it; sub-agent runs compute their own set
        // in the spawn arm and never see this filter).
        let allowed = crate::harness::profile_admitted(
            crate::harness::normalize_profile(hooks.profile.as_deref()),
            &admitted,
        );
        self.run_inner(goal, plan, ctx, budget, allowed, 0, &hooks).await
    }

    /// Piece 91 — execute ONE tool call outside the agent loop,
    /// through the same hook pipeline the loop uses (schema →
    /// budget → scope pre-hooks; trace + citation post-hooks).
    /// This is the MCP server's execution path. Admission is
    /// enforced HERE, at execution level: only the read-only MCP
    /// subset ([`crate::harness::MCP_PLUGINS`]) may run, and the
    /// hooks are the defaults — no write seam is attached, so a
    /// write plugin could not execute even if it were named.
    /// Like every executor path, failures come back as an `error`
    /// outcome; this never returns Err.
    pub async fn execute_single(&self, tool: &str, args: Value, visible_docs: Vec<String>) -> SingleCallOutcome {
        let started = Instant::now();
        if !crate::harness::registry().mcp_admits(tool) {
            let msg = format!(
                "tool '{tool}' is not exposed for single-call execution — the MCP surface serves only the read-only harness plugins ({}).",
                crate::harness::MCP_PLUGINS.join(", ")
            );
            let mut out = error_outcome(tool, &args, msg);
            out.duration_ms = started.elapsed().as_millis() as u64;
            return out.into();
        }
        let ctx = ToolRunContext {
            scope_docs: None,
            visible_docs: Some(visible_docs),
            scope_names: Vec::new(),
            terms: Vec::new(),
            citator: crate::query::CitatorContext::default(),
            // Single-call (MCP) execution: no composer toggles.
            web: false,
            thinking: false,
        };
        let call = ToolCallReq { tool: tool.to_string(), args };
        self.execute_call(
            &call,
            &ctx,
            RunBudget { max_steps: Some(1), max_tokens: None },
            0,
            0,
            0,
            &ToolRunHooks::default(),
        )
        .await
        .into()
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_inner(
        &self,
        goal: &str,
        plan: &[PlannedStep],
        ctx: ToolRunContext,
        budget: RunBudget,
        allowed: Vec<String>,
        depth: usize,
        hooks: &ToolRunHooks,
    ) -> Result<ToolRun> {
        let max_steps = budget.max_steps.unwrap_or(usize::MAX).max(1);
        let system = self.system_prompt(&allowed, &ctx, plan);
        let mut transcript = format!("GOAL: {goal}");
        let mut findings: Vec<String> = Vec::new();
        let mut trace: Vec<ToolTraceEntry> = Vec::new();
        let mut citations: Vec<Citation> = Vec::new();
        let mut seen_chunks: HashSet<String> = HashSet::new();
        let mut tokens_estimate: u64 = 0;
        let mut steps_done: usize = 0;
        // Empty-search cap: a vault_search that returns no citations
        // means the vault has nothing on the goal. One rephrase is
        // allowed (a first query can simply be badly worded); after
        // the second consecutive empty result further vault_search
        // calls are refused at execution, so the loop can never burn
        // the run rephrasing a question the vault cannot answer.
        let mut empty_vault_searches: usize = 0;
        let mut vault_search_blocked = false;
        let mut stopped = "finished".to_string();
        let mut final_report: Option<String> = None;
        let mut proposals: Vec<EditProposalInfo> = Vec::new();
        let mut drafts: Vec<DraftInfo> = Vec::new();
        let mut exports: Vec<ExportInfo> = Vec::new();
        // Piece 98 — the run's thinking traces, in turn order.
        let mut thinking: Vec<String> = Vec::new();
        // Live-event sequence numbers: ToolCall and ToolResult are
        // emitted in call order, so the k-th result pairs with the
        // k-th call.
        let mut calls_emitted: usize = 0;
        let mut results_emitted: usize = 0;

        for _turn in 0..MAX_TURNS {
            // Piece 92 — live cancellation lands between turns:
            // once set, no further model or tool call is made.
            if hooks
                .cancel
                .as_ref()
                .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
                .unwrap_or(false)
            {
                stopped = "cancelled".to_string();
                break;
            }
            // Budget gates sit between turns/calls; a run always makes
            // at least one tool call (a cap is not a veto).
            if steps_done > 0 {
                if steps_done >= max_steps {
                    stopped = "budget".to_string();
                    break;
                }
                if let Some(cap) = budget.max_tokens {
                    if tokens_estimate >= cap {
                        stopped = "budget_tokens".to_string();
                        break;
                    }
                }
            }
            let prompt = format!(
                "{transcript}\n\nRespond with the next JSON action (one tool call, a calls batch, or the final answer)."
            );
            let (raw, turn_tokens) = match self.llm_call(&system, &prompt).await {
                Ok(v) => v,
                Err(e) => {
                    // A dead provider ends the run with what we have;
                    // the synthesis below reports from the findings.
                    transcript.push_str(&format!("\n\n[model call failed: {e}]"));
                    stopped = if steps_done == 0 { "turn_cap".to_string() } else { stopped.clone() };
                    break;
                }
            };
            tokens_estimate += turn_tokens;
            // Piece 98 — when Thinking is on, the model's
            // `thinking` field (if any) is collected and projected
            // live; when off, nothing is extracted, so an unasked
            // trace never reaches the user.
            if ctx.thinking {
                if let Some(trace) = extract_thinking(&raw) {
                    thinking.push(trace.clone());
                    emit(&hooks.sink, ToolLoopEvent::Thinking { text: trace });
                }
            }
            match parse_action(&raw) {
                ModelAction::Final(text) => {
                    trace.push(ToolTraceEntry {
                        n: trace.len() + 1,
                        tool: "finish".to_string(),
                        args_digest: String::new(),
                        status: "ok".to_string(),
                        error: None,
                        result_chars: text.chars().count(),
                        tokens_estimate: turn_tokens,
                        duration_ms: 0,
                        child: None,
                    });
                    final_report = Some(text);
                    break;
                }
                ModelAction::Invalid(why) => {
                    trace.push(ToolTraceEntry {
                        n: trace.len() + 1,
                        tool: "model".to_string(),
                        args_digest: String::new(),
                        status: "error".to_string(),
                        error: Some(why.clone()),
                        result_chars: 0,
                        tokens_estimate: turn_tokens,
                        duration_ms: 0,
                        child: None,
                    });
                    transcript.push_str(&format!("\n\nERROR: {why}"));
                }
                ModelAction::Calls(calls) => {
                    // Partition the batch: spawns run concurrently
                    // with each other; the rest execute in order.
                    let mut results: Vec<Option<CallOutcome>> = Vec::new();
                    results.resize_with(calls.len(), || None);
                    let spawn_idx: Vec<usize> = calls
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.tool == "spawn_subagent")
                        .map(|(i, _)| i)
                        .collect();
                    if spawn_idx.len() > 1 {
                        for &i in &spawn_idx {
                            calls_emitted += 1;
                            emit(
                                &hooks.sink,
                                ToolLoopEvent::ToolCall {
                                    n: calls_emitted,
                                    tool: calls[i].tool.clone(),
                                    args_digest: args_digest(&calls[i].tool, &calls[i].args),
                                },
                            );
                        }
                        let futs = spawn_idx.iter().map(|&i| {
                            self.execute_call(&calls[i], &ctx, budget, tokens_estimate, steps_done, depth, hooks)
                        });
                        let outs = futures::future::join_all(futs).await;
                        for (k, out) in outs.into_iter().enumerate() {
                            results[spawn_idx[k]] = Some(out);
                        }
                    }
                    for (i, call) in calls.iter().enumerate() {
                        if steps_done >= max_steps && steps_done > 0 {
                            stopped = "budget".to_string();
                            break;
                        }
                        if results[i].is_some() {
                            // A spawn already executed above; account it.
                            let out = results[i].take().unwrap();
                            steps_done += 1;
                            tokens_estimate += out.tokens_estimate;
                            self.absorb(out, &mut trace, &mut transcript, &mut findings, &mut citations, &mut seen_chunks, &mut proposals, &mut drafts, &mut exports, &hooks.sink, &mut results_emitted);
                            continue;
                        }
                        // Piece 92 — cancellation between the
                        // calls of a batch, before anything else
                        // is emitted or executed.
                        if hooks
                            .cancel
                            .as_ref()
                            .map(|c| c.load(std::sync::atomic::Ordering::SeqCst))
                            .unwrap_or(false)
                        {
                            stopped = "cancelled".to_string();
                            break;
                        }
                        calls_emitted += 1;
                        emit(
                            &hooks.sink,
                            ToolLoopEvent::ToolCall {
                                n: calls_emitted,
                                tool: call.tool.clone(),
                                args_digest: args_digest(&call.tool, &call.args),
                            },
                        );
                        // Piece 93 (P0) — per-run proposal guard:
                        // at most ONE pending proposal per (run,
                        // document), and at most 3 proposals per
                        // run. A repeat call creates NOTHING and
                        // is fed back as an error — this is the
                        // execution-level stop for the duplicate-
                        // proposal loop seen in production (one
                        // instruction re-proposed 11 times).
                        let guard_msg = if call.tool == "vault_search" && vault_search_blocked {
                            Some(
                                "vault_search already returned no relevant documents twice in this run — do not search again; answer from the findings so far, or say plainly the vault has nothing on this."
                                    .to_string(),
                            )
                        } else if matches!(
                            call.tool.as_str(),
                            "edit_document" | "create_document" | "delete_document"
                        ) {
                            let kind = match call.tool.as_str() {
                                "edit_document" => "edit",
                                "create_document" => "create",
                                _ => "delete",
                            };
                            // Only still-pending proposals count:
                            // an auto-applied one (Piece 93 grant)
                            // is completed work, not a pending ask.
                            let proposals: Vec<&EditProposalInfo> = proposals
                                .iter()
                                .filter(|p| p.auto_applied.is_none())
                                .collect();
                            if proposals.len() >= 3 {
                                Some(
                                    "this run has already created 3 proposals — the per-run proposal limit. \
                                     Do not propose further changes in this run; finish your answer and let the user decide the pending proposals."
                                        .to_string(),
                                )
                            } else if kind == "create" {
                                let title = call.args.get("title").and_then(|v| v.as_str()).unwrap_or("");
                                proposals
                                    .iter()
                                    .find(|p| p.kind == "create" && p.doc_title.eq_ignore_ascii_case(title))
                                    .map(|p| {
                                        format!(
                                            "a create proposal for “{}” is already proposed in this run (proposal {}, pending the user's approval) — do not propose it again; finish your answer.",
                                            p.doc_title, p.edit_id
                                        )
                                    })
                            } else {
                                let doc_id = call.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                                proposals
                                    .iter()
                                    .find(|p| p.kind == kind && p.doc_id == doc_id)
                                    .map(|p| {
                                        format!(
                                            "an {} for this document is already proposed in this run (proposal {}, pending the user's approval) — do not propose it again; finish your answer.",
                                            if kind == "edit" { "edit" } else { "deletion" },
                                            p.edit_id
                                        )
                                    })
                            }
                        } else {
                            None
                        };
                        // Piece 92 — admission is enforced at
                        // execution, not just in the prompt: a call
                        // to a tool outside this run's admitted set
                        // (a write plugin under the Research
                        // profile, a seam plugin without its seam)
                        // is refused and fed back, never executed.
                        let out = if let Some(msg) = guard_msg {
                            error_outcome(&call.tool, &call.args, msg)
                        } else if call.tool != "finish" && !allowed.iter().any(|a| a == &call.tool) {
                            let msg = format!(
                                "tool \"{}\" is not admitted for this run{} — use one of the listed tools",
                                call.tool,
                                hooks.profile.as_ref().map(|_| format!(
                                    " (profile: {})",
                                    crate::harness::normalize_profile(hooks.profile.as_deref())
                                )).unwrap_or_default()
                            );
                            error_outcome(&call.tool, &call.args, msg)
                        } else {
                            self.execute_call(call, &ctx, budget, tokens_estimate, steps_done, depth, hooks)
                                .await
                        };
                        steps_done += 1;
                        tokens_estimate += out.tokens_estimate;
                        let out_tool = out.tool.clone();
                        let out_status = out.status.clone();
                        let out_citations = out.citations.len();
                        self.absorb(out, &mut trace, &mut transcript, &mut findings, &mut citations, &mut seen_chunks, &mut proposals, &mut drafts, &mut exports, &hooks.sink, &mut results_emitted);
                        if out_tool == "vault_search" && out_status == "ok" {
                            if out_citations == 0 {
                                empty_vault_searches += 1;
                                transcript.push_str("\n\nNOTE: vault_search returned no relevant documents — do not call vault_search again with a rephrased query unless the goal changed; answer from the findings so far, or say plainly the vault has nothing on this.");
                                if empty_vault_searches >= 2 {
                                    vault_search_blocked = true;
                                }
                            } else {
                                empty_vault_searches = 0;
                            }
                        }
                    }
                    if stopped == "budget" || stopped == "cancelled" {
                        break;
                    }
                }
            }
        }
        if final_report.is_none() && stopped == "finished" {
            stopped = "turn_cap".to_string();
        }

        let final_report = match final_report {
            Some(text) => text,
            // Piece 92 — a cancelled run commits no synthesized
            // report: the record states the stop plainly and keeps
            // whatever findings were already gathered. No extra
            // model call is spent on a run the user stopped.
            None if stopped == "cancelled" => {
                if findings.is_empty() {
                    "This run was stopped by the user before it completed any work.".to_string()
                } else {
                    format!(
                        "This run was stopped by the user. Work completed before the stop:\n\n{}",
                        findings.join("\n\n")
                    )
                }
            }
            None => {
                // No model-authored final: synthesize from the
                // findings, labelled partial when a budget/turn cap
                // (or a provider failure) cut the run short.
                emit(
                    &hooks.sink,
                    ToolLoopEvent::Status {
                        message: "Writing the final answer from the findings gathered so far…".to_string(),
                    },
                );
                let findings_text = if findings.is_empty() {
                    "(no findings were gathered)".to_string()
                } else {
                    findings.join("\n\n")
                };
                let note = if stopped == "finished" {
                    ""
                } else {
                    "\n\nIMPORTANT: the run stopped early (budget or turn limit); this report covers only the completed tool calls — say so plainly at the top."
                };
                match self
                    .llm_call(
                        SYNTH_SYSTEM,
                        &format!("GOAL: {goal}\n\nFINDINGS:\n{findings_text}{note}"),
                    )
                    .await
                {
                    Ok((text, tokens)) => {
                        tokens_estimate += tokens;
                        text
                    }
                    Err(e) => format!(
                        "The run ended ({stopped}) and the final report could not be generated ({e}). Findings gathered:\n\n{}",
                        findings.join("\n\n")
                    ),
                }
            }
        };

        // Drafts are artifacts, not prose: whatever the model wrote
        // as its final answer, each draft is attached verbatim below
        // it (Piece 87) — the text the user reads and downloads is
        // the drafter's own, never the model's re-typing of it.
        let mut final_report = final_report;
        for d in &drafts {
            final_report.push_str(&format!(
                "\n\n---\n\n## Draft — {}\n\n{}",
                d.kind_label, d.text
            ));
        }

        // Live projection of the completed answer: sources first
        // (the Ask stream convention), then the report in deltas.
        if let Some(s) = &hooks.sink {
            if !citations.is_empty() {
                s(ToolLoopEvent::Sources {
                    citations: citations.clone(),
                });
            }
            for chunk in delta_chunks(&final_report) {
                s(ToolLoopEvent::Delta { text: chunk });
            }
        }

        Ok(ToolRun {
            goal: goal.to_string(),
            trace,
            final_report,
            citations,
            stopped,
            tokens_estimate,
            plan: plan.to_vec(),
            proposals,
            drafts,
            exports,
            thinking,
        })
    }

    /// Fold one executed call into the run's trace, transcript,
    /// findings, and citation set — and project it to the live event
    /// sink, when one is attached.
    #[allow(clippy::too_many_arguments)]
    fn absorb(
        &self,
        out: CallOutcome,
        trace: &mut Vec<ToolTraceEntry>,
        transcript: &mut String,
        findings: &mut Vec<String>,
        citations: &mut Vec<Citation>,
        seen_chunks: &mut HashSet<String>,
        proposals: &mut Vec<EditProposalInfo>,
        drafts: &mut Vec<DraftInfo>,
        exports: &mut Vec<ExportInfo>,
        sink: &Option<ToolEventSink>,
        results_emitted: &mut usize,
    ) {
        for c in &out.citations {
            if seen_chunks.insert(c.chunk_id.clone()) {
                citations.push(c.clone());
            }
        }
        drafts.extend(out.drafts.iter().cloned());
        for export in &out.exports {
            exports.push(export.clone());
            emit(
                sink,
                ToolLoopEvent::ExportCreated {
                    export: export.clone(),
                },
            );
        }
        if out.status == "ok" {
            findings.push(format!(
                "## {} ({})\n{}",
                out.tool, out.args_digest, out.result_text
            ));
        }
        transcript.push_str(&format!(
            "\n\nTOOL RESULT [{}]: {}",
            out.tool,
            cap_feed(&out.result_text)
        ));
        *results_emitted += 1;
        emit(
            sink,
            ToolLoopEvent::ToolResult {
                n: *results_emitted,
                tool: out.tool.clone(),
                status: out.status.clone(),
                summary: result_summary(&out),
                result_chars: out.result_chars,
                tokens_estimate: out.tokens_estimate,
                duration_ms: out.duration_ms,
                child: out.child.clone(),
            },
        );
        for proposal in &out.proposals {
            proposals.push(proposal.clone());
            emit(
                sink,
                ToolLoopEvent::EditProposed {
                    proposal: proposal.clone(),
                },
            );
        }
        trace.push(ToolTraceEntry {
            n: trace.len() + 1,
            tool: out.tool,
            args_digest: out.args_digest,
            status: out.status,
            error: out.error,
            result_chars: out.result_chars,
            tokens_estimate: out.tokens_estimate,
            duration_ms: out.duration_ms,
            child: out.child,
        });
    }

    /// Execute one tool call through the harness hook pipeline
    /// (Piece 88): pre-execute hooks run inside the inner executor
    /// (a rejection becomes the call's error outcome), and every
    /// completed call — ok or error — is observed by the
    /// post-execute hooks here.
    #[allow(clippy::too_many_arguments)]
    async fn execute_call(
        &self,
        call: &ToolCallReq,
        ctx: &ToolRunContext,
        parent_budget: RunBudget,
        parent_tokens_so_far: u64,
        parent_steps_so_far: usize,
        depth: usize,
        hooks: &ToolRunHooks,
    ) -> CallOutcome {
        let out = self
            .execute_call_inner(
                call,
                ctx,
                parent_budget,
                parent_tokens_so_far,
                parent_steps_so_far,
                depth,
                hooks,
            )
            .await;
        self.pipeline().post_execute(&crate::harness::ToolCallRecord {
            tool: out.tool.clone(),
            args_digest: out.args_digest.clone(),
            status: out.status.clone(),
            error: out.error.clone(),
            result_chars: out.result_chars,
            tokens_estimate: out.tokens_estimate,
            duration_ms: out.duration_ms,
            citations: out.citations.len(),
        });
        out
    }

    /// Execute one validated-or-not tool call. Every failure mode —
    /// unknown tool, disallowed tool, bad arguments, scope refusal,
    /// upstream error — returns an `error` outcome whose text is fed
    /// back to the model; this function never returns Err.
    #[allow(clippy::too_many_arguments)]
    async fn execute_call_inner(
        &self,
        call: &ToolCallReq,
        ctx: &ToolRunContext,
        parent_budget: RunBudget,
        parent_tokens_so_far: u64,
        parent_steps_so_far: usize,
        depth: usize,
        hooks: &ToolRunHooks,
    ) -> CallOutcome {
        let started = Instant::now();
        let digest = args_digest(&call.tool, &call.args);
        let mut out = CallOutcome {
            tool: call.tool.clone(),
            args_digest: digest,
            status: "ok".to_string(),
            error: None,
            result_text: String::new(),
            result_chars: 0,
            tokens_estimate: 0,
            duration_ms: 0,
            citations: Vec::new(),
            child: None,
            proposals: Vec::new(),
            drafts: Vec::new(),
            exports: Vec::new(),
        };
        let fail = |out: &mut CallOutcome, started: Instant, msg: String| {
            out.status = "error".to_string();
            out.error = Some(msg.clone());
            out.result_text = format!("ERROR: {msg}");
            out.result_chars = out.result_text.chars().count();
            out.duration_ms = started.elapsed().as_millis() as u64;
        };

        if tool_def(&call.tool).is_none() {
            fail(&mut out, started, format!("unknown tool \"{}\" — use one of the listed tools", call.tool));
            return out;
        }
        // Harness pre-execute waterfall (Piece 88): schema
        // validation, budget guard, Workspace-scope guard. A hook
        // rejection is this call's error outcome — fed back to the
        // model exactly like any other tool error, never a crash.
        let call_ctx = crate::harness::ToolCallContext {
            tool: call.tool.clone(),
            args: call.args.clone(),
            scope_docs: ctx.scope_docs.clone(),
            steps_done: parent_steps_so_far,
            tokens_so_far: parent_tokens_so_far,
            max_steps: parent_budget.max_steps,
            max_tokens: parent_budget.max_tokens,
        };
        if let Err(msg) = self.pipeline().pre_execute(&call_ctx) {
            fail(&mut out, started, msg);
            return out;
        }

        let opts = AskOptions {
            brief_vault: None,
            refine_terms: ctx.terms.clone(),
            fallback_scope: None,
        };
        let effective_scope = ctx.effective_scope();
        let strict = effective_scope.is_some();

        match call.tool.as_str() {
            "vault_search" => {
                let query = call.args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let top_k = call.args.get("top_k").and_then(|v| v.as_u64()).unwrap_or(4) as usize;
                match self
                    .query
                    .query_opts(query, QueryMode::Mix, top_k, effective_scope.clone(), strict, &opts, ctx.citator.clone())
                    .await
                {
                    Ok(ans) => {
                        out.tokens_estimate = usage::estimate_tokens(query) + usage::estimate_tokens(&ans.answer);
                        out.result_text = with_scope_note(&ans);
                        out.citations = ans.citations;
                    }
                    Err(e) => fail(&mut out, started, format!("vault_search failed: {e}")),
                }
            }
            "web_research" => {
                let query = call.args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let web_results = call.args.get("web_results").and_then(|v| v.as_u64()).unwrap_or(3) as usize;
                // Piece 98 — the Web toggle gates at execution
                // level: with Web off the call fails fast with a
                // plain reason instead of burning a sidecar run
                // the user did not ask for.
                if !ctx.web {
                    fail(
                        &mut out,
                        started,
                        "web search is off for this run — turn Web on in the composer to allow live web sources; answer from the vault instead".to_string(),
                    );
                } else {
                    match self
                        .query
                        .query_with_web(query, QueryMode::Mix, 4, web_results, effective_scope.clone(), strict, ctx.citator.clone(), &opts)
                        .await
                    {
                        Ok(ans) => {
                            out.tokens_estimate = usage::estimate_tokens(query) + usage::estimate_tokens(&ans.answer);
                            out.result_text = with_scope_note(&ans);
                            out.citations = ans.citations;
                        }
                        Err(e) => fail(&mut out, started, format!("web_research failed: {e}")),
                    }
                }
            }
            "deep_research" => {
                let question = call.args.get("question").and_then(|v| v.as_str()).unwrap_or("");
                // Piece 98 — the toggle is the master switch: a
                // model-asked web=true means nothing with Web off.
                let web = ctx.web && call.args.get("web").and_then(|v| v.as_bool()).unwrap_or(false);
                if ctx.scope_docs.is_some() {
                    // The research pipeline retrieves over the whole
                    // vault (its evidence legs take no scope) — running
                    // it here would breach the run's hard Workspace
                    // boundary, so it refuses and says why.
                    fail(
                        &mut out,
                        started,
                        "deep_research runs over the whole vault and cannot be confined to this run's Workspace — use vault_search or graph_query for a Workspace-scoped question, or run the research from an unscoped chat".to_string(),
                    );
                } else {
                    match self.query.research(question, web, &ctx.terms, ctx.citator.clone(), effective_scope.clone()).await {
                        Ok(report) => {
                            out.tokens_estimate = usage::estimate_tokens(question)
                                + usage::estimate_tokens(&report.conclusion);
                            out.result_text = format_research_report(&report);
                            out.citations = report.citations;
                        }
                        Err(e) => fail(&mut out, started, format!("deep_research failed: {e}")),
                    }
                }
            }
            "draft_document" => {
                let kind = call.args.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let instructions = call.args.get("instructions").and_then(|v| v.as_str()).unwrap_or("");
                match &hooks.draft_generator {
                    None => fail(
                        &mut out,
                        started,
                        "draft_document is not available in this run — drafting is offered from the Agent Chat, where the draft is attached to the conversation".to_string(),
                    ),
                    Some(generator) => match generator.generate_draft(kind, instructions).await {
                        Ok(info) => {
                            out.tokens_estimate = usage::estimate_tokens(instructions)
                                + usage::estimate_tokens(&info.text);
                            out.result_text = format!(
                                "DRAFT ({}) — the full text below is attached verbatim under your final answer; introduce it briefly, do not reproduce or summarise it:\n\n{}",
                                info.kind_label, info.text
                            );
                            out.result_chars = out.result_text.chars().count();
                            out.citations = info.citations.clone();
                            out.drafts.push(info);
                        }
                        Err(msg) => fail(&mut out, started, format!("draft_document failed: {msg}")),
                    },
                }
            }
            "analyze_documents" => {
                let action = call.args.get("action").and_then(|v| v.as_str()).unwrap_or("");
                let question = call.args.get("question").and_then(|v| v.as_str());
                let document_ids: Vec<String> = call.args
                    .get("document_ids")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                if document_ids.is_empty() {
                    fail(&mut out, started, "analyze_documents needs at least one document id in document_ids".to_string());
                } else {
                    match &hooks.analyzer {
                        None => fail(
                            &mut out,
                            started,
                            "analyze_documents is not available in this run — structured document analysis is offered from the Agent Chat".to_string(),
                        ),
                        Some(analyzer) => match analyzer.analyze_documents(action, question, &document_ids, &effective_scope).await {
                            Ok(info) => {
                                out.tokens_estimate = usage::estimate_tokens(&info.text);
                                out.result_text = info.text.clone();
                                out.result_chars = out.result_text.chars().count();
                                out.citations = info.citations.clone();
                            }
                            Err(msg) => fail(&mut out, started, format!("analyze_documents failed: {msg}")),
                        },
                    }
                }
            }
            "run_workflow" => {
                let workflow = call.args.get("workflow").and_then(|v| v.as_str()).unwrap_or("");
                let input = call.args.get("input").and_then(|v| v.as_str()).unwrap_or("");
                match &hooks.workflow_runner {
                    None => fail(
                        &mut out,
                        started,
                        "run_workflow is not available in this run — the fixed workflows are offered from the Agent Chat".to_string(),
                    ),
                    Some(runner) => match runner.run_workflow(workflow, input).await {
                        Ok(info) => {
                            out.tokens_estimate = info.tokens_estimate;
                            out.result_text = format!(
                                "WORKFLOW REPORT — {} (stopped: {}). Ground your answer in this report and cite its sources; do not invent steps or findings beyond it:\n\n{}",
                                info.name, info.stopped, info.report
                            );
                            out.result_chars = out.result_text.chars().count();
                            out.citations = info.citations.clone();
                        }
                        Err(msg) => fail(&mut out, started, format!("run_workflow failed: {msg}")),
                    },
                }
            }
            "team_research" => {
                let team_goal = call.args.get("goal").and_then(|v| v.as_str()).unwrap_or("");
                match &hooks.team_researcher {
                    None => fail(
                        &mut out,
                        started,
                        "team_research is not available in this run — the autonomous research team is offered from the agent chat, where its report lands in the conversation".to_string(),
                    ),
                    Some(team) => match team.run_team(team_goal, &effective_scope).await {
                        Ok(info) => {
                            out.tokens_estimate = info.tokens_estimate;
                            let members = if info.members.is_empty() {
                                String::new()
                            } else {
                                format!("\nTeam: {}", info.members.join("; "))
                            };
                            out.result_text = format!(
                                "RESEARCH TEAM REPORT (stopped: {}).{} Ground your answer in this reconciled report and cite its sources; do not invent findings beyond it:\n\n{}",
                                info.stopped, members, info.report
                            );
                            out.result_chars = out.result_text.chars().count();
                            out.citations = info.citations.clone();
                        }
                        Err(msg) => fail(&mut out, started, format!("team_research failed: {msg}")),
                    },
                }
            }
            "graph_query" => {
                let query = call.args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let mode = match call.args.get("mode").and_then(|v| v.as_str()) {
                    Some("local") => QueryMode::Local,
                    Some("global") => QueryMode::Global,
                    Some("mix") => QueryMode::Mix,
                    _ => QueryMode::Hybrid,
                };
                match self
                    .query
                    .query_opts(query, mode, 5, effective_scope.clone(), strict, &opts, ctx.citator.clone())
                    .await
                {
                    Ok(ans) => {
                        out.tokens_estimate = usage::estimate_tokens(query) + usage::estimate_tokens(&ans.answer);
                        out.result_text = with_scope_note(&ans);
                        out.citations = ans.citations;
                    }
                    Err(e) => fail(&mut out, started, format!("graph_query failed: {e}")),
                }
            }
            "read_document" => {
                let doc_id = call.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                if !ctx.doc_allowed(doc_id) {
                    {
                        fail(
                            &mut out,
                            started,
                            format!(
                                "document {doc_id} is outside this run's Workspace — a tool run can only read documents inside its scope; use list_workspace to see what is available"
                            ),
                        );
                        return out;
                    }
                }
                match self.catalog.document_text(doc_id, READ_CAP).await {
                    Ok(text) if !text.trim().is_empty() => {
                        let title = self.catalog.doc_title(doc_id).unwrap_or_else(|| doc_id.to_string());
                        out.result_chars = text.chars().count();
                        out.result_text = format!("DOCUMENT {doc_id} — {title}\n\n{text}");
                        out.tokens_estimate = usage::estimate_tokens(&text);
                        out.duration_ms = started.elapsed().as_millis() as u64;
                        return out;
                    }
                    Ok(_) => fail(&mut out, started, format!("document {doc_id} has no readable text")),
                    Err(e) => fail(&mut out, started, format!("read_document failed: {e}")),
                }
            }
            "list_workspace" => {
                let entries = self.catalog.list_documents();
                let lines: Vec<String> = match &effective_scope {
                    Some(scope) => {
                        let by_id: std::collections::HashMap<&str, &DocListEntry> =
                            entries.iter().map(|e| (e.id.as_str(), e)).collect();
                        // Own/Space documents before corpus, so
                        // the 100 cap lists discoverable user
                        // documents even against a 36k corpus.
                        let mut ordered: Vec<&String> = scope.iter().collect();
                        ordered.sort_by_key(|id| {
                            by_id.get(id.as_str()).map(|e| e.corpus).unwrap_or(true)
                        });
                        ordered
                            .into_iter()
                            .take(100)
                            .map(|id| match by_id.get(id.as_str()) {
                                Some(e) => format!("- {} · {} ({} chunks)", e.id, e.title, e.chunks),
                                None => format!("- {id} · (title unavailable)"),
                            })
                            .collect()
                    }
                    None => {
                        let mut ordered: Vec<&DocListEntry> = entries.iter().collect();
                        ordered.sort_by_key(|e| e.corpus);
                        ordered
                            .into_iter()
                            .take(100)
                            .map(|e| format!("- {} · {} ({} chunks)", e.id, e.title, e.chunks))
                            .collect()
                    }
                };
                out.result_text = if lines.is_empty() {
                    "(no documents available to this run)".to_string()
                } else {
                    lines.join("\n")
                };
            }
            "edit_document" => {
                let doc_id = call.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                let instruction = call.args.get("instruction").and_then(|v| v.as_str()).unwrap_or("");
                if !ctx.doc_allowed(doc_id) {
                    {
                        fail(
                            &mut out,
                            started,
                            format!(
                                "document {doc_id} is outside this run's Workspace — edits can only be proposed for documents inside the run's scope; use list_workspace to see what is available"
                            ),
                        );
                        return out;
                    }
                }
                match &hooks.edit_proposer {
                    None => fail(
                        &mut out,
                        started,
                        "edit_document is not available in this run — document edits are proposed from the Agent Chat, where the user reviews and approves them".to_string(),
                    ),
                    Some(proposer) => match proposer.propose_edit(doc_id, instruction).await {
                        Ok(info) => {
                            out.tokens_estimate = usage::estimate_tokens(instruction)
                                + usage::estimate_tokens(&info.diff.summary_line());
                            out.result_text = match &info.auto_applied {
                                // Piece 93: the thread holds an
                                // approval grant for edits — the
                                // seam already applied the write.
                                Some(receipt) => format!(
                                    "EDIT AUTO-APPROVED for “{}” (proposal {}) under this thread's approval grant and APPLIED: {}. The document HAS been changed — say so plainly.",
                                    info.doc_title,
                                    info.edit_id,
                                    receipt
                                ),
                                None => format!(
                                    "EDIT PROPOSED for “{}” (proposal {}): {}. NOTHING has been written back — the proposal is pending the user's approval. In your final answer, say the edit is proposed and awaiting approval; do not say the document has been changed.",
                                    info.doc_title,
                                    info.edit_id,
                                    info.diff.summary_line()
                                ),
                            };
                            out.result_chars = out.result_text.chars().count();
                            out.proposals.push(info);
                        }
                        Err(msg) => fail(&mut out, started, format!("edit_document failed: {msg}")),
                    },
                }
            }
            "create_document" => {
                let title = call.args.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let content = call.args.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let format = call.args.get("format").and_then(|v| v.as_str());
                match &hooks.create_proposer {
                    None => fail(
                        &mut out,
                        started,
                        "create_document is not available in this run — new documents are proposed from the Agent Chat, where the user reviews and approves them".to_string(),
                    ),
                    Some(proposer) => match proposer.propose_create(title, content, format).await {
                        Ok(info) => {
                            out.tokens_estimate = usage::estimate_tokens(title) + usage::estimate_tokens(content);
                            out.result_text = match &info.auto_applied {
                                Some(receipt) => format!(
                                    "CREATE AUTO-APPROVED for a new document titled “{}” (proposal {}) under this thread's approval grant and APPLIED: {}. The document EXISTS now — say so plainly.",
                                    info.doc_title, info.edit_id, receipt
                                ),
                                None => format!(
                                    "CREATE PROPOSED for a new document titled “{}” (proposal {}): the user must approve it before the document is created in the vault. NOTHING has been filed yet. In your final answer, say the document is proposed and awaiting approval; do not say it exists.",
                                    info.doc_title, info.edit_id
                                ),
                            };
                            out.result_chars = out.result_text.chars().count();
                            out.proposals.push(info);
                        }
                        Err(msg) => fail(&mut out, started, format!("create_document failed: {msg}")),
                    },
                }
            }
            "delete_document" => {
                let doc_id = call.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                if !ctx.doc_allowed(doc_id) {
                    {
                        fail(
                            &mut out,
                            started,
                            format!(
                                "document {doc_id} is outside this run's Workspace — deletions can only be proposed for documents inside the run's scope; use list_workspace to see what is available"
                            ),
                        );
                        return out;
                    }
                }
                match &hooks.delete_proposer {
                    None => fail(
                        &mut out,
                        started,
                        "delete_document is not available in this run — document deletions are proposed from the Agent Chat, where the user reviews and approves them".to_string(),
                    ),
                    Some(proposer) => match proposer.propose_delete(doc_id).await {
                        Ok(info) => {
                            out.result_text = match &info.auto_applied {
                                Some(receipt) => format!(
                                    "DELETE AUTO-APPROVED for “{}” (proposal {}) under this thread's approval grant and APPLIED: {}. The document IS deleted — say so plainly.",
                                    info.doc_title, info.edit_id, receipt
                                ),
                                None => format!(
                                    "DELETE PROPOSED for “{}” (proposal {}): {} chunks would be removed. NOTHING has been deleted — the proposal is pending the user's approval. In your final answer, say the deletion is proposed and awaiting approval; do not say the document is gone.",
                                    info.doc_title, info.edit_id, info.chunk_count
                                ),
                            };
                            out.result_chars = out.result_text.chars().count();
                            out.proposals.push(info);
                        }
                        Err(msg) => fail(&mut out, started, format!("delete_document failed: {msg}")),
                    },
                }
            }
            "rename_document" => {
                let doc_id = call.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                let new_title = call.args.get("new_title").and_then(|v| v.as_str()).unwrap_or("");
                if !ctx.doc_allowed(doc_id) {
                    {
                        fail(
                            &mut out,
                            started,
                            format!(
                                "document {doc_id} is outside this run's Workspace — documents can only be renamed inside the run's scope; use list_workspace to see what is available"
                            ),
                        );
                        return out;
                    }
                }
                match &hooks.doc_admin {
                    None => fail(
                        &mut out,
                        started,
                        "rename_document is not available in this run — document administration is offered from the Agent Chat".to_string(),
                    ),
                    Some(admin) => match admin.rename_document(doc_id, new_title, &ctx.scope_docs).await {
                        Ok(summary) => {
                            out.result_text = summary;
                        }
                        Err(msg) => fail(&mut out, started, format!("rename_document failed: {msg}")),
                    },
                }
            }
            "file_document" => {
                let doc_id = call.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                let workspace = call.args.get("workspace").and_then(|v| v.as_str()).unwrap_or("");
                let move_doc = call.args.get("move").and_then(|v| v.as_bool()).unwrap_or(false);
                if !ctx.doc_allowed(doc_id) {
                    {
                        fail(
                            &mut out,
                            started,
                            format!(
                                "document {doc_id} is outside this run's Workspace — only documents inside the run's scope can be filed from here; use list_workspace to see what is available"
                            ),
                        );
                        return out;
                    }
                }
                match &hooks.doc_admin {
                    None => fail(
                        &mut out,
                        started,
                        "file_document is not available in this run — document administration is offered from the Agent Chat".to_string(),
                    ),
                    Some(admin) => match admin.file_document(doc_id, workspace, move_doc, &ctx.scope_docs).await {
                        Ok(summary) => {
                            out.result_text = summary;
                        }
                        Err(msg) => fail(&mut out, started, format!("file_document failed: {msg}")),
                    },
                }
            }
            "export_document" => {
                let doc_id = call.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                let format = call
                    .args
                    .get("format")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "pdf".to_string());
                if !ctx.doc_allowed(doc_id) {
                    {
                        fail(
                            &mut out,
                            started,
                            format!(
                                "document {doc_id} is outside this run's Workspace — exports can only be made for documents inside the run's scope; use list_workspace to see what is available"
                            ),
                        );
                        return out;
                    }
                }
                match &hooks.document_exporter {
                    None => fail(
                        &mut out,
                        started,
                        "export_document is not available in this run — document exports are offered from the Agent Chat, where the file is attached under the answer as a download".to_string(),
                    ),
                    Some(exporter) => match exporter.export_document(doc_id, &format).await {
                        Ok(info) => {
                            out.result_text = format!(
                                "EXPORTED “{}” as {} — the file “{}” is attached under your final answer as a download button. Tell the user the file is attached below; do NOT invent or print a URL.",
                                info.doc_title,
                                info.format.to_uppercase(),
                                info.filename
                            );
                            out.result_chars = out.result_text.chars().count();
                            out.exports.push(info);
                        }
                        Err(msg) => fail(&mut out, started, format!("export_document failed: {msg}")),
                    },
                }
            }
            "spawn_subagent" => {
                if depth >= 1 {
                    fail(
                        &mut out,
                        started,
                        "sub-agents cannot spawn sub-agents — do this part of the work yourself with your own tools".to_string(),
                    );
                    return out;
                }
                let goal = call.args.get("goal").and_then(|v| v.as_str()).unwrap_or("");
                // Tool subset, computed by the harness registry
                // (Piece 88): the requested names a sub-agent may
                // use (never spawn itself, never a seam plugin,
                // never an unknown name). Default: the registry's
                // sub-agent set.
                let reg = crate::harness::registry();
                let mut child_tools: Vec<String> = match call.args.get("tools").and_then(|v| v.as_array()) {
                    Some(names) => names
                        .iter()
                        .filter_map(|v| v.as_str())
                        .filter(|n| reg.subagent_may_use(n))
                        .map(|n| n.to_string())
                        .collect(),
                    None => reg.admitted_names(crate::harness::RunAudience::SubAgent, &[]),
                };
                if child_tools.is_empty() {
                    child_tools = vec!["vault_search".to_string()];
                }
                // Budget carving: the child gets at most what the
                // parent has left (tokens and steps), and at most
                // what the call requested.
                let req_tokens = call.args.get("max_tokens").and_then(|v| v.as_u64());
                let req_steps = call.args.get("max_steps").and_then(|v| v.as_u64()).map(|n| n as usize);
                let child_tokens = {
                    let parent_left = parent_budget
                        .max_tokens
                        .map(|cap| cap.saturating_sub(parent_tokens_so_far));
                    let mut v = req_tokens.unwrap_or(DEFAULT_CHILD_TOKEN_BUDGET);
                    if let Some(left) = parent_left {
                        v = v.min(left.max(1));
                    }
                    v.max(1)
                };
                let child_steps = {
                    let mut v = req_steps.unwrap_or(DEFAULT_CHILD_STEPS);
                    if let Some(cap) = parent_budget.max_steps {
                        v = v.min(cap.saturating_sub(parent_steps_so_far).max(1));
                    }
                    v.max(1)
                };
                let child_budget = RunBudget {
                    max_steps: Some(child_steps),
                    max_tokens: Some(child_tokens),
                };
                // The child inherits the parent's scope and request
                // options unchanged — confinement cannot widen. It
                // gets NO hooks: no live sink (the parent reports it)
                // and no edit proposer — proposals are a top-level,
                // user-watched act, like spawning itself.
                let child_ctx = ctx.clone();
                match Box::pin(self.run_inner(goal, &[], child_ctx, child_budget, child_tools, depth + 1, &ToolRunHooks::default())).await {
                    Ok(child) => {
                        out.tokens_estimate = child.tokens_estimate;
                        out.result_text = format!(
                            "SUB-AGENT REPORT (stopped: {}, {} tool calls, ~{} tokens):\n{}",
                            child.stopped,
                            child.trace.iter().filter(|t| t.tool != "finish" && t.tool != "model").count(),
                            child.tokens_estimate,
                            child.final_report
                        );
                        out.citations = child.citations;
                        out.child = Some(ToolChildSummary {
                            goal: goal.to_string(),
                            stopped: child.stopped.clone(),
                            steps: child.trace.len(),
                            tokens_estimate: child.tokens_estimate,
                        });
                    }
                    Err(e) => fail(&mut out, started, format!("sub-agent failed: {e}")),
                }
            }
            _ => fail(&mut out, started, format!("tool \"{}\" is not executable", call.tool)),
        }

        if out.status == "ok" && out.result_chars == 0 {
            out.result_chars = out.result_text.chars().count();
        }
        out.duration_ms = started.elapsed().as_millis() as u64;
        out
    }
}

fn with_scope_note(ans: &crate::query::QueryAnswer) -> String {
    match &ans.scope_note {
        Some(note) => format!("{}\n\n[scope note: {note}]", ans.answer),
        None => ans.answer.clone(),
    }
}

/// Flatten a [`crate::research::ResearchReport`] into the text a
/// tool result feeds the model: verdict first, then the weighed
/// hypotheses with their evidence markers, conflicts, open points,
/// and the decisions only the user can make — the Research page's
/// own shape, in prose.
fn format_research_report(report: &crate::research::ResearchReport) -> String {
    let mut out = format!(
        "DEEP RESEARCH REPORT — {}\n\nConclusion: {}",
        report.question, report.conclusion
    );
    if let Some(line) = &report.governing_line {
        out.push_str(&format!("\nGoverning authority: {line}"));
    }
    if let Some(note) = &report.web_note {
        out.push_str(&format!("\nWeb note: {note}"));
    }
    out.push_str("\n\nHypotheses:");
    for h in &report.hypotheses {
        out.push_str(&format!(
            "\n- [{}] {} (prediction: {})",
            h.status, h.question, h.prediction
        ));
        for ev in &h.evidence {
            out.push_str(&format!("\n  · {} {}", ev.claim, ev.source));
        }
    }
    if !report.conflicts.is_empty() {
        out.push_str("\n\nConflicts:");
        for c in &report.conflicts {
            out.push_str(&format!(
                "\n- {}: A: {} / B: {}",
                c.topic, c.position_a, c.position_b
            ));
        }
    }
    if !report.open_points.is_empty() {
        out.push_str("\n\nOpen points:");
        for p in &report.open_points {
            out.push_str(&format!("\n- {p}"));
        }
    }
    if !report.decisions.is_empty() {
        out.push_str("\n\nFor the user to decide:");
        for d in &report.decisions {
            out.push_str(&format!("\n- {d}"));
        }
    }
    out
}

/// Build an error outcome fed back to the model — the shape
/// every refusal in the loop shares (admission, proposal guard,
/// single-call refusal).
fn error_outcome(tool: &str, args: &Value, msg: String) -> CallOutcome {
    let mut out = CallOutcome {
        tool: tool.to_string(),
        args_digest: args_digest(tool, args),
        status: "error".to_string(),
        error: Some(msg.clone()),
        result_text: format!("ERROR: {msg}"),
        result_chars: 0,
        tokens_estimate: 0,
        duration_ms: 0,
        citations: Vec::new(),
        child: None,
        proposals: Vec::new(),
        drafts: Vec::new(),
        exports: Vec::new(),
    };
    out.result_chars = out.result_text.chars().count();
    out
}

struct CallOutcome {
    tool: String,
    args_digest: String,
    status: String,
    error: Option<String>,
    result_text: String,
    result_chars: usize,
    tokens_estimate: u64,
    duration_ms: u64,
    citations: Vec<Citation>,
    child: Option<ToolChildSummary>,
    proposals: Vec<EditProposalInfo>,
    drafts: Vec<DraftInfo>,
    exports: Vec<ExportInfo>,
}

/// Piece 91 — the public result of [`ToolAgent::execute_single`]
/// (the MCP server's execution path); the loop's internal
/// `CallOutcome` stays private to this module.
#[derive(Debug, Clone, Serialize)]
pub struct SingleCallOutcome {
    pub tool: String,
    /// ok | error
    pub status: String,
    pub error: Option<String>,
    pub result_text: String,
    pub duration_ms: u64,
    pub tokens_estimate: u64,
    pub citations: Vec<Citation>,
}

impl From<CallOutcome> for SingleCallOutcome {
    fn from(out: CallOutcome) -> Self {
        Self {
            tool: out.tool,
            status: out.status,
            error: out.error,
            result_text: out.result_text,
            duration_ms: out.duration_ms,
            tokens_estimate: out.tokens_estimate,
            citations: out.citations,
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::embeddings::MockEmbeddings;
    use crate::graph::InMemoryGraphStore;
    use crate::llm::LlmClient;
    use crate::vector_store::InMemoryVectorStore;
    use crate::web::NoopWebSearch;
    use std::collections::{HashMap, VecDeque};
    use std::sync::Mutex;

    /// An LLM that scripts the TOOL-LOOP turns (matched by the tool
    /// system prompt), returns a fixed synthesis for the partial-report
    /// prompt, and a fixed grounded answer for every other (query
    /// pipeline) prompt.
    struct ScriptedLlm {
        tool_script: Mutex<VecDeque<String>>,
        synth: String,
        answer: String,
    }

    impl ScriptedLlm {
        fn new(script: Vec<&str>) -> Self {
            Self {
                tool_script: Mutex::new(script.into_iter().map(|s| s.to_string()).collect()),
                synth: "Synthesized partial report.".to_string(),
                answer: "Vault findings [doc:0].".to_string(),
            }
        }
    }

    #[async_trait]
    impl LlmClient for ScriptedLlm {
        async fn complete(&self, system: &str, _user: &str) -> Result<String> {
            let response = if system.contains("autonomous legal-research agent with tools") {
                self.tool_script
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| "{\"final\": \"Script exhausted.\"}".to_string())
            } else if system.contains("ended before the agent produced its own final answer") {
                self.synth.clone()
            } else {
                self.answer.clone()
            };
            usage::record_llm(
                usage::estimate_tokens(system) + 10,
                usage::estimate_tokens(&response),
            );
            Ok(response)
        }
    }

    struct FakeCatalog {
        docs: HashMap<String, (String, String)>, // id -> (title, text)
    }

    fn fake_catalog() -> FakeCatalog {
        let mut docs = HashMap::new();
        docs.insert(
            "doc-a".to_string(),
            (
                "Tenancy note".to_string(),
                "The security deposit is refundable within 30 days of vacating.".to_string(),
            ),
        );
        docs.insert(
            "doc-b".to_string(),
            (
                "Other workspace doc".to_string(),
                "This document belongs to a different workspace.".to_string(),
            ),
        );
        FakeCatalog { docs }
    }

    #[async_trait]
    impl DocCatalog for FakeCatalog {
        async fn document_text(&self, doc_id: &str, _max_chars: usize) -> Result<String> {
            self.docs
                .get(doc_id)
                .map(|(_, text)| text.clone())
                .ok_or_else(|| Error::NotFound(format!("document {doc_id}")))
        }
        fn list_documents(&self) -> Vec<DocListEntry> {
            self.docs
                .iter()
                .map(|(id, (title, _))| DocListEntry { id: id.clone(), title: title.clone(), chunks: 1, corpus: false })
                .collect()
        }
        fn doc_title(&self, doc_id: &str) -> Option<String> {
            self.docs.get(doc_id).map(|(title, _)| title.clone())
        }
    }

    fn agent_with(script: Vec<&str>) -> ToolAgent {
        let svc = QueryService::new(
            Arc::new(MockEmbeddings::new(8)),
            Arc::new(InMemoryVectorStore::new()),
            Arc::new(InMemoryGraphStore::new()),
            Arc::new(ScriptedLlm::new(script)),
            Arc::new(|_: &str| None),
            Arc::new(NoopWebSearch),
            None,
        );
        ToolAgent::new(Arc::new(svc), Arc::new(fake_catalog()))
    }

    fn call(tool: &str, args: Value) -> ToolCallReq {
        ToolCallReq { tool: tool.to_string(), args }
    }

    // -- schema validation -------------------------------------------------

    #[test]
    fn schema_validation_rejects_bad_arguments() {
        let def = tool_def("vault_search").unwrap();
        assert!(validate_tool_args(&def, &json!({ "query": "rent" })).is_ok());
        // Missing required.
        let e = validate_tool_args(&def, &json!({})).unwrap_err();
        assert!(e.contains("missing required argument \"query\""), "{e}");
        // Wrong type.
        let e = validate_tool_args(&def, &json!({ "query": 42 })).unwrap_err();
        assert!(e.contains("must be string"), "{e}");
        // Integer bounds.
        let e = validate_tool_args(&def, &json!({ "query": "x", "top_k": 99 })).unwrap_err();
        assert!(e.contains("<= 10"), "{e}");
        // Enum.
        let graph = tool_def("graph_query").unwrap();
        let e = validate_tool_args(&graph, &json!({ "query": "x", "mode": "sideways" })).unwrap_err();
        assert!(e.contains("must be one of"), "{e}");
        assert!(validate_tool_args(&graph, &json!({ "query": "x", "mode": "local" })).is_ok());
        // Array item types.
        let spawn = tool_def("spawn_subagent").unwrap();
        let e = validate_tool_args(&spawn, &json!({ "goal": "g", "tools": [1, 2] })).unwrap_err();
        assert!(e.contains("array of string"), "{e}");
        // Non-object args.
        assert!(validate_tool_args(&def, &json!("query")).is_err());
    }

    #[test]
    fn parse_action_handles_calls_batches_finals_and_garbage() {
        match parse_action("{\"tool\": \"vault_search\", \"args\": {\"query\": \"x\"}}") {
            ModelAction::Calls(c) => {
                assert_eq!(c.len(), 1);
                assert_eq!(c[0].tool, "vault_search");
            }
            _ => panic!("expected one call"),
        }
        match parse_action("{\"calls\": [{\"tool\": \"list_workspace\", \"args\": {}}, {\"tool\": \"read_document\", \"args\": {\"doc_id\": \"doc-a\"}}]}") {
            ModelAction::Calls(c) => assert_eq!(c.len(), 2),
            _ => panic!("expected a batch"),
        }
        match parse_action("{\"final\": \"the report\"}") {
            ModelAction::Final(t) => assert_eq!(t, "the report"),
            _ => panic!("expected final"),
        }
        assert!(matches!(parse_action("I will search the vault now."), ModelAction::Invalid(_)));
        assert!(matches!(parse_action("{\"something\": true}"), ModelAction::Invalid(_)));
    }

    // -- workspace confinement, exercised at the execution seam -----------

    #[tokio::test]
    async fn read_document_is_confined_to_the_run_workspace() {
        let agent = agent_with(vec![]);
        let ctx = ToolRunContext {
            scope_docs: Some(vec!["doc-a".to_string()]),
            ..Default::default()
        };
        // Outside the scope: refused, even though the document exists.
        let out = agent
            .execute_call(&call("read_document", json!({ "doc_id": "doc-b" })), &ctx, RunBudget::default(), 0, 0, 0, &ToolRunHooks::default())
            .await;
        assert_eq!(out.status, "error");
        assert!(out.result_text.contains("outside this run's Workspace"), "{}", out.result_text);
        // Inside the scope: the document's own text comes back.
        let out = agent
            .execute_call(&call("read_document", json!({ "doc_id": "doc-a" })), &ctx, RunBudget::default(), 0, 0, 0, &ToolRunHooks::default())
            .await;
        assert_eq!(out.status, "ok");
        assert!(out.result_text.contains("security deposit is refundable"));
        // list_workspace shows only the scoped document.
        let out = agent
            .execute_call(&call("list_workspace", json!({})), &ctx, RunBudget::default(), 0, 0, 0, &ToolRunHooks::default())
            .await;
        assert_eq!(out.status, "ok");
        assert!(out.result_text.contains("doc-a"));
        assert!(!out.result_text.contains("doc-b"));
    }

    #[tokio::test]
    async fn subagent_cannot_spawn_and_unknown_tools_error_out() {
        let agent = agent_with(vec![]);
        let ctx = ToolRunContext::default();
        // Depth 1 = already a sub-agent: spawning is refused.
        let out = agent
            .execute_call(&call("spawn_subagent", json!({ "goal": "deeper" })), &ctx, RunBudget::default(), 0, 0, 1, &ToolRunHooks::default())
            .await;
        assert_eq!(out.status, "error");
        assert!(out.result_text.contains("cannot spawn"));
        // Unknown tool: an error outcome, not a crash.
        let out = agent
            .execute_call(&call("teleport", json!({})), &ctx, RunBudget::default(), 0, 0, 0, &ToolRunHooks::default())
            .await;
        assert_eq!(out.status, "error");
        assert!(out.result_text.contains("unknown tool"));
    }

    // -- the loop -----------------------------------------------------------

    #[tokio::test]
    async fn schema_rejections_are_fed_back_and_the_run_recovers() {
        let agent = agent_with(vec![
            "{\"tool\": \"vault_search\", \"args\": {}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": 42}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"tenancy deposit\"}}",
            "{\"final\": \"Recovered report.\"}",
        ]);
        let run = agent
            .run("deposit rules", &[], ToolRunContext::default(), RunBudget::default())
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert_eq!(run.final_report, "Recovered report.");
        let errors: Vec<&ToolTraceEntry> = run.trace.iter().filter(|t| t.status == "error").collect();
        assert_eq!(errors.len(), 2);
        assert!(errors[0].error.as_deref().unwrap().contains("missing required argument"));
        assert!(errors[1].error.as_deref().unwrap().contains("must be string"));
        assert!(run.trace.iter().any(|t| t.tool == "vault_search" && t.status == "ok"));
        assert!(run.trace.iter().any(|t| t.tool == "finish"));
    }

    #[tokio::test]
    async fn token_budget_stops_the_loop_with_a_partial_report() {
        // The model would search forever; a 1-token budget must stop
        // it after the first call and still produce a report.
        let agent = agent_with(vec![
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q1\"}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q2\"}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q3\"}}",
        ]);
        let run = agent
            .run(
                "endless goal",
                &[],
                ToolRunContext::default(),
                RunBudget { max_steps: None, max_tokens: Some(1) },
            )
            .await
            .unwrap();
        assert_eq!(run.stopped, "budget_tokens");
        let calls: Vec<&ToolTraceEntry> = run.trace.iter().filter(|t| t.tool == "vault_search").collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(run.final_report, "Synthesized partial report.");
        assert!(run.tokens_estimate > 0);
    }

    #[tokio::test]
    async fn step_budget_stops_the_loop() {
        let agent = agent_with(vec![
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q1\"}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q2\"}}",
            "{\"final\": \"never reached\"}",
        ]);
        let run = agent
            .run(
                "capped goal",
                &[],
                ToolRunContext::default(),
                RunBudget { max_steps: Some(1), max_tokens: None },
            )
            .await
            .unwrap();
        assert_eq!(run.stopped, "budget");
        assert_eq!(run.trace.iter().filter(|t| t.tool == "vault_search").count(), 1);
    }

    // -- Direct-answer gate ------------------------------------------------

    #[test]
    fn direct_answer_gate() {
        // The reported failure: a greeting must never reach retrieval.
        assert!(is_direct_answer("say hi to me in punjabi", false, false));
        assert!(is_direct_answer("hi", false, false));
        assert!(is_direct_answer("Sat Sri Akal", false, false));
        assert!(is_direct_answer("good morning", false, false));
        assert!(is_direct_answer("thanks!", false, false));
        assert!(is_direct_answer("what is the capital of France?", false, false));
        assert!(is_direct_answer("what does section 144 say?", false, false));
        // Greetings stay direct even with Web on; general questions do not.
        assert!(is_direct_answer("hi", false, true));
        assert!(!is_direct_answer(
            "what is the capital of France?",
            false, true
        ));
        // Anything that asks for document work goes through the loop.
        assert!(!is_direct_answer("summarize the GST Council PDF", false, false));
        assert!(!is_direct_answer("find my lease", false, false));
        assert!(!is_direct_answer("draft a notice", false, false));
        assert!(!is_direct_answer("help me draft a notice", false, false));
        assert!(!is_direct_answer(
            "search the vault for tenancy cases",
            false, false
        ));
        assert!(!is_direct_answer(
            "what does my lease say about the deposit?",
            false, false
        ));
        // A referenced document is never a direct turn.
        assert!(!is_direct_answer("hi", true, false));
        // Word-boundary care: "already" must not trip "read".
        assert!(is_direct_answer("I already told you, thanks", false, false));
        // Pasted text is not conversation.
        assert!(!is_direct_answer(&"x".repeat(1001), false, false));
        assert!(!is_direct_answer("", false, false));
    }

    #[tokio::test]
    async fn empty_vault_search_is_capped_after_two() {
        // The model would rephrase and search forever on a question
        // the vault cannot answer; after two consecutive empty
        // results the third search is refused at execution and the
        // run still finishes with its own final answer.
        let agent = agent_with(vec![
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q1\"}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q2\"}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q3\"}}",
            "{\"final\": \"Done.\"}",
        ]);
        let run = agent
            .run("unanswerable goal", &[], ToolRunContext::default(), RunBudget::default())
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert_eq!(run.final_report, "Done.");
        let ok_searches: Vec<&ToolTraceEntry> = run
            .trace
            .iter()
            .filter(|t| t.tool == "vault_search" && t.status == "ok")
            .collect();
        assert_eq!(ok_searches.len(), 2, "only two empty searches execute");
        let blocked: Vec<&ToolTraceEntry> = run
            .trace
            .iter()
            .filter(|t| t.tool == "vault_search" && t.status == "error")
            .collect();
        assert_eq!(blocked.len(), 1);
        assert!(
            blocked[0]
                .error
                .as_deref()
                .unwrap()
                .contains("already returned no relevant documents"),
            "{:?}",
            blocked[0].error
        );
    }

    #[tokio::test]
    async fn answer_direct_returns_plain_text_without_tools() {
        let agent = agent_with(vec![]);
        let (text, tokens) = agent.answer_direct("hi").await.unwrap();
        assert_eq!(text, "Vault findings [doc:0].");
        assert!(tokens > 0);
    }

    #[tokio::test]
    async fn subagent_budget_is_carved_from_the_parent() {
        // Parent spawns a child with a 1-token carve-out; the child's
        // own script would search repeatedly but its carved budget
        // stops it after one call, and its spend lands in the parent.
        let agent = agent_with(vec![
            "{\"tool\": \"spawn_subagent\", \"args\": {\"goal\": \"research deposits\", \"max_tokens\": 1}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"deposit law\"}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"deposit law again\"}}",
            "{\"final\": \"Parent report.\"}",
        ]);
        let run = agent
            .run("deposit goal", &[], ToolRunContext::default(), RunBudget::default())
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert_eq!(run.final_report, "Parent report.");
        let spawn = run
            .trace
            .iter()
            .find(|t| t.tool == "spawn_subagent")
            .expect("spawn recorded in the trace");
        assert_eq!(spawn.status, "ok");
        let child = spawn.child.as_ref().expect("child summary on the spawn entry");
        assert_eq!(child.goal, "research deposits");
        assert_eq!(child.stopped, "budget_tokens");
        assert_eq!(child.steps, 1, "the carved budget stopped the child after one call");
        assert!(child.tokens_estimate > 0);
        assert!(
            run.tokens_estimate >= child.tokens_estimate,
            "child spend must land in the parent's totals"
        );
    }

    // -- Piece 86: the edit seam and the live event stream --------------

    /// Records every proposal request; stands in for the server's
    /// Piece 85 propose path.
    struct FakeProposer {
        calls: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl EditProposer for FakeProposer {
        async fn propose_edit(
            &self,
            doc_id: &str,
            instruction: &str,
        ) -> std::result::Result<EditProposalInfo, String> {
            self.calls
                .lock()
                .unwrap()
                .push((doc_id.to_string(), instruction.to_string()));
            Ok(EditProposalInfo {
                edit_id: "edit-1".to_string(),
                doc_id: doc_id.to_string(),
                doc_title: "Tenancy note".to_string(),
                instruction: instruction.to_string(),
                diff: crate::edits::compute_diff("old text", "new text"),
                kind: "edit".to_string(),
                chunk_count: 0,
                content_preview: String::new(),
                auto_applied: None,
            })
        }
    }

    fn edit_hooks(proposer: &Arc<FakeProposer>) -> ToolRunHooks {
        ToolRunHooks {
            sink: None,
            edit_proposer: Some(proposer.clone() as Arc<dyn EditProposer>),
            allow_edit: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn edit_document_creates_a_proposal_and_writes_nothing() {
        let agent = agent_with(vec![
            "{\"tool\": \"edit_document\", \"args\": {\"doc_id\": \"doc-a\", \"instruction\": \"extend the deposit window to 45 days\"}}",
            "{\"final\": \"The edit is proposed and awaiting your approval.\"}",
        ]);
        let proposer = Arc::new(FakeProposer { calls: Mutex::new(Vec::new()) });
        let run = agent
            .run_hooked(
                "extend the deposit window in the tenancy note",
                &[],
                ToolRunContext::default(),
                RunBudget::default(),
                edit_hooks(&proposer),
            )
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        // Exactly one proposal, parked — the loop has no write path:
        // a proposal is all an edit call can ever produce.
        assert_eq!(proposer.calls.lock().unwrap().len(), 1);
        assert_eq!(run.proposals.len(), 1);
        assert_eq!(run.proposals[0].edit_id, "edit-1");
        assert_eq!(run.proposals[0].doc_id, "doc-a");
        let entry = run.trace.iter().find(|t| t.tool == "edit_document").unwrap();
        assert_eq!(entry.status, "ok");
    }

    #[tokio::test]
    async fn edit_document_without_a_proposer_is_clean_feedback() {
        let agent = agent_with(vec![
            "{\"tool\": \"edit_document\", \"args\": {\"doc_id\": \"doc-a\", \"instruction\": \"fix it\"}}",
            "{\"final\": \"Editing is not available here.\"}",
        ]);
        let run = agent
            .run_hooked(
                "fix the tenancy note",
                &[],
                ToolRunContext::default(),
                RunBudget::default(),
                ToolRunHooks { sink: None, edit_proposer: None, allow_edit: true, ..Default::default() },
            )
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert!(run.proposals.is_empty());
        let entry = run.trace.iter().find(|t| t.tool == "edit_document").unwrap();
        assert_eq!(entry.status, "error");
        // Piece 92: without a proposer the plugin is not admitted,
        // and admission refusal at execution is the clean feedback.
        assert!(entry.error.as_deref().unwrap().contains("not admitted"), "{:?}", entry.error);
    }

    #[tokio::test]
    async fn edit_document_is_confined_to_the_run_workspace() {
        let agent = agent_with(vec![
            "{\"tool\": \"edit_document\", \"args\": {\"doc_id\": \"doc-b\", \"instruction\": \"fix it\"}}",
            "{\"final\": \"Cannot edit outside the workspace.\"}",
        ]);
        let proposer = Arc::new(FakeProposer { calls: Mutex::new(Vec::new()) });
        let ctx = ToolRunContext {
            scope_docs: Some(vec!["doc-a".to_string()]),
            ..Default::default()
        };
        let run = agent
            .run_hooked("fix the other workspace's doc", &[], ctx, RunBudget::default(), edit_hooks(&proposer))
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert!(run.proposals.is_empty());
        assert_eq!(proposer.calls.lock().unwrap().len(), 0, "a confined run must never reach the proposer");
        let entry = run.trace.iter().find(|t| t.tool == "edit_document").unwrap();
        assert_eq!(entry.status, "error");
    }

    #[tokio::test]
    async fn subagent_cannot_propose_edits() {
        let agent = agent_with(vec![
            "{\"tool\": \"spawn_subagent\", \"args\": {\"goal\": \"child branch\", \"tools\": [\"edit_document\", \"vault_search\"]}}",
            "{\"tool\": \"edit_document\", \"args\": {\"doc_id\": \"doc-a\", \"instruction\": \"change it\"}}",
            "{\"final\": \"Child report.\"}",
            "{\"final\": \"Parent report.\"}",
        ]);
        let proposer = Arc::new(FakeProposer { calls: Mutex::new(Vec::new()) });
        let run = agent
            .run_hooked(
                "delegate and edit",
                &[],
                ToolRunContext::default(),
                RunBudget::default(),
                edit_hooks(&proposer),
            )
            .await
            .unwrap();
        assert_eq!(run.final_report, "Parent report.");
        assert_eq!(
            proposer.calls.lock().unwrap().len(),
            0,
            "the child's edit attempt must never reach the proposer (children get no edit seam)"
        );
        assert!(run.proposals.is_empty());
    }

    #[tokio::test]
    async fn research_routes_to_web_research() {
        let agent = agent_with(vec![
            "{\"tool\": \"web_research\", \"args\": {\"query\": \"latest rent control ruling\"}}",
            "{\"final\": \"Researched report.\"}",
        ]);
        // Piece 98 — the Web toggle is the gate: the run must
        // carry web=true for web_research to execute at all.
        let ctx = ToolRunContext { web: true, ..Default::default() };
        let run = agent
            .run("what is the latest ruling", &[], ctx, RunBudget::default())
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert!(run.trace.iter().any(|t| t.tool == "web_research" && t.status == "ok"));
        assert!(run.proposals.is_empty());
    }

    /// Piece 98 — with Web off (the default) a web_research call
    /// fails fast with a plain reason instead of touching the
    /// sidecar, and the run still finishes from the vault.
    #[tokio::test]
    async fn web_research_refuses_when_web_toggle_off() {
        let agent = agent_with(vec![
            "{\"tool\": \"web_research\", \"args\": {\"query\": \"latest rent control ruling\"}}",
            "{\"final\": \"Corpus-only report.\"}",
        ]);
        let run = agent
            .run("what is the latest ruling", &[], ToolRunContext::default(), RunBudget::default())
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        let entry = run.trace.iter().find(|t| t.tool == "web_research").expect("web_research traced");
        assert_eq!(entry.status, "error");
        assert!(entry.error.as_deref().unwrap_or("").contains("web search is off"), "{:?}", entry.error);
    }

    /// Piece 98 — the thinking extractor: a `thinking` field is
    /// pulled from fenced or bare JSON, and an absent or empty
    /// field yields nothing.
    #[test]
    fn thinking_extracted_from_model_replies() {
        assert_eq!(
            extract_thinking("```json\n{\"thinking\": \"weigh the two readings\", \"tool\": \"vault_search\", \"args\": {\"query\": \"x\"}}\n```"),
            Some("weigh the two readings".to_string())
        );
        assert_eq!(
            extract_thinking("{\"final\": \"done\"}"),
            None
        );
        assert_eq!(
            extract_thinking("{\"thinking\": \"   \", \"final\": \"done\"}"),
            None
        );
        assert_eq!(
            extract_thinking("no json here at all"),
            None
        );
    }

    /// Piece 98 — Thinking on: the traces from each model reply
    /// land on the run (in turn order) and stream as Thinking
    /// events; Thinking off: nothing is collected, even when the
    /// model writes a thinking field anyway.
    #[tokio::test]
    async fn thinking_trace_collected_and_streamed_when_on() {
        let agent = agent_with(vec![
            "{\"thinking\": \"first check the vault\", \"tool\": \"vault_search\", \"args\": {\"query\": \"tenancy deposit\"}}",
            "{\"thinking\": \"the vault answered it\", \"final\": \"The deposit is refundable.\"}",
        ]);
        let events: Arc<Mutex<Vec<ToolLoopEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_events = events.clone();
        let hooks = ToolRunHooks {
            sink: Some(Arc::new(move |ev| sink_events.lock().unwrap().push(ev))),
            ..Default::default()
        };
        let ctx = ToolRunContext { thinking: true, ..Default::default() };
        let run = agent
            .run_hooked("what is the deposit rule", &[], ctx, RunBudget::default(), hooks)
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert_eq!(run.thinking, vec!["first check the vault".to_string(), "the vault answered it".to_string()]);
        let streamed: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ToolLoopEvent::Thinking { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed, run.thinking);

        // Off: the same scripted replies produce no traces.
        let agent = agent_with(vec![
            "{\"thinking\": \"first check the vault\", \"tool\": \"vault_search\", \"args\": {\"query\": \"tenancy deposit\"}}",
            "{\"thinking\": \"the vault answered it\", \"final\": \"The deposit is refundable.\"}",
        ]);
        let run = agent
            .run("what is the deposit rule", &[], ToolRunContext::default(), RunBudget::default())
            .await
            .unwrap();
        assert!(run.thinking.is_empty());
    }

    #[tokio::test]
    async fn events_stream_calls_results_and_answer_deltas_in_order() {
        let agent = agent_with(vec![
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"tenancy deposit\"}}",
            "{\"final\": \"The deposit is refundable within thirty days of vacating the premises.\"}",
        ]);
        let events: Arc<Mutex<Vec<ToolLoopEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_events = events.clone();
        let hooks = ToolRunHooks {
            sink: Some(Arc::new(move |ev| sink_events.lock().unwrap().push(ev))),
            edit_proposer: None,
            allow_edit: false,
            ..Default::default()
        };
        let run = agent
            .run_hooked("deposit rules", &[], ToolRunContext::default(), RunBudget::default(), hooks)
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        let evs = events.lock().unwrap();
        let call_at = evs
            .iter()
            .position(|e| matches!(e, ToolLoopEvent::ToolCall { tool, .. } if tool == "vault_search"))
            .expect("a tool_call event for vault_search");
        let result_at = evs
            .iter()
            .position(|e| matches!(e, ToolLoopEvent::ToolResult { tool, status, .. } if tool == "vault_search" && status == "ok"))
            .expect("a tool_result event for vault_search");
        assert!(call_at < result_at, "the call event must precede its result event");
        // Answer deltas concatenate to the exact final report.
        let streamed: String = evs
            .iter()
            .filter_map(|e| match e {
                ToolLoopEvent::Delta { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed, run.final_report);
        assert!(!streamed.is_empty());
        // A pure question produced no edit activity.
        assert!(evs.iter().all(|e| !matches!(e, ToolLoopEvent::EditProposed { .. })));
    }

    #[tokio::test]
    async fn edit_proposal_is_projected_to_the_event_sink() {
        let agent = agent_with(vec![
            "{\"tool\": \"edit_document\", \"args\": {\"doc_id\": \"doc-a\", \"instruction\": \"extend the window\"}}",
            "{\"final\": \"Proposed.\"}",
        ]);
        let proposer = Arc::new(FakeProposer { calls: Mutex::new(Vec::new()) });
        let events: Arc<Mutex<Vec<ToolLoopEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_events = events.clone();
        let mut hooks = edit_hooks(&proposer);
        hooks.sink = Some(Arc::new(move |ev| sink_events.lock().unwrap().push(ev)));
        agent
            .run_hooked("extend the window", &[], ToolRunContext::default(), RunBudget::default(), hooks)
            .await
            .unwrap();
        let evs = events.lock().unwrap();
        let proposed = evs
            .iter()
            .find_map(|e| match e {
                ToolLoopEvent::EditProposed { proposal } => Some(proposal),
                _ => None,
            })
            .expect("an edit_proposed event");
        assert_eq!(proposed.edit_id, "edit-1");
        assert_eq!(proposed.diff.added.len(), 1);
    }

    // -- Piece 87: deep_research + draft_document ---------------------------

    struct FakeDrafter;

    #[async_trait]
    impl DraftGenerator for FakeDrafter {
        async fn generate_draft(
            &self,
            kind: &str,
            instructions: &str,
        ) -> std::result::Result<DraftInfo, String> {
            Ok(DraftInfo {
                kind: kind.to_string(),
                kind_label: "Legal notice".to_string(),
                text: format!("NOTICE TEXT for: {instructions}"),
                citations: Vec::new(),
            })
        }
    }

    fn draft_hooks() -> ToolRunHooks {
        ToolRunHooks {
            draft_generator: Some(Arc::new(FakeDrafter)),
            allow_draft: true,
            ..Default::default()
        }
    }

    struct FakeAnalyzer;

    #[async_trait]
    impl DocumentAnalyzer for FakeAnalyzer {
        async fn analyze_documents(
            &self,
            action: &str,
            _question: Option<&str>,
            document_ids: &[String],
            _scope_docs: &Option<Vec<String>>,
        ) -> std::result::Result<AnalysisInfo, String> {
            Ok(AnalysisInfo {
                text: format!("ANALYSIS {action} over {}", document_ids.join("+")),
                citations: Vec::new(),
            })
        }
    }

    struct FakeWorkflowRunner;

    #[async_trait]
    impl WorkflowRunner for FakeWorkflowRunner {
        async fn run_workflow(
            &self,
            workflow: &str,
            _input: &str,
        ) -> std::result::Result<WorkflowInfo, String> {
            Ok(WorkflowInfo {
                name: format!("Workflow {workflow}"),
                report: "WORKFLOW REPORT BODY".to_string(),
                citations: Vec::new(),
                tokens_estimate: 42,
                stopped: "finished".to_string(),
            })
        }
    }

    fn full_hooks() -> ToolRunHooks {
        ToolRunHooks {
            analyzer: Some(Arc::new(FakeAnalyzer)),
            allow_analyze: true,
            workflow_runner: Some(Arc::new(FakeWorkflowRunner)),
            allow_workflow: true,
            ..Default::default()
        }
    }

    #[test]
    fn new_capability_schemas_validate() {
        let a = tool_def("analyze_documents").unwrap();
        assert!(validate_tool_args(&a, &json!({"action": "summary", "document_ids": ["d1"]})).is_ok());
        assert!(validate_tool_args(&a, &json!({"action": "bogus", "document_ids": ["d1"]})).is_err());
        assert!(validate_tool_args(&a, &json!({"action": "summary"})).is_err());
        let w = tool_def("run_workflow").unwrap();
        assert!(validate_tool_args(&w, &json!({"workflow": "memo_draft", "input": "x"})).is_ok());
        assert!(validate_tool_args(&w, &json!({"workflow": "nope", "input": "x"})).is_err());
        let names = all_tool_names();
        assert!(!names.contains(&"analyze_documents".to_string()), "seam-gated");
        assert!(!names.contains(&"run_workflow".to_string()), "seam-gated");
    }

    #[tokio::test]
    async fn analyze_and_workflow_tools_run_through_their_seams() {
        let agent = agent_with(vec![
            "{\"tool\": \"analyze_documents\", \"args\": {\"action\": \"clauses\", \"document_ids\": [\"doc-1\", \"doc-2\"]}}",
            "{\"tool\": \"run_workflow\", \"args\": {\"workflow\": \"contract_review\", \"input\": \"review the tenancy\"}}",
            "{\"final\": \"Done.\"}",
        ]);
        let run = agent
            .run_hooked("analyse and review", &[], ToolRunContext::default(), RunBudget::default(), full_hooks())
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        let ok_tools: Vec<&str> = run.trace.iter().filter(|t| t.status == "ok").map(|t| t.tool.as_str()).collect();
        assert!(ok_tools.contains(&"analyze_documents"), "{ok_tools:?}");
        assert!(ok_tools.contains(&"run_workflow"), "{ok_tools:?}");
    }

    #[tokio::test]
    async fn capability_tools_without_seams_feed_back_an_error() {
        let agent = agent_with(vec![
            "{\"tool\": \"analyze_documents\", \"args\": {\"action\": \"summary\", \"document_ids\": [\"doc-1\"]}}",
            "{\"final\": \"Understood.\"}",
        ]);
        // Hooks carry the tools in the allowed set only when seams
        // exist; without seams the call never reaches execute — so
        // drive run_inner's gate the way run_hooked would not: use
        // full hooks minus the analyzer seam but force the tool via
        // a hooked run whose allow flag is on and seam missing.
        let hooks = ToolRunHooks { allow_analyze: true, ..Default::default() };
        let run = agent
            .run_hooked("summarise doc-1", &[], ToolRunContext::default(), RunBudget::default(), hooks)
            .await
            .unwrap();
        // Not offered without the seam: the model cannot call it,
        // so the scripted call is rejected and the run still ends.
        assert_eq!(run.stopped, "finished");
    }

    #[test]
    fn seam_gated_tools_stay_out_of_the_default_registry_view() {
        let names = all_tool_names();
        assert!(names.contains(&"deep_research".to_string()), "deep research needs no seam");
        assert!(!names.contains(&"edit_document".to_string()));
        assert!(!names.contains(&"draft_document".to_string()));
        let chat = chat_tool_names();
        assert!(chat.contains(&"edit_document".to_string()));
        assert!(chat.contains(&"draft_document".to_string()));
        assert!(chat.contains(&"deep_research".to_string()));
    }

    #[test]
    fn new_tool_schemas_validate() {
        let draft = tool_def("draft_document").unwrap();
        assert!(
            validate_tool_args(&draft, &json!({ "kind": "legal_notice", "instructions": "x" })).is_ok()
        );
        assert!(
            validate_tool_args(&draft, &json!({ "kind": "custom", "instructions": "x" })).is_ok()
        );
        let e = validate_tool_args(&draft, &json!({ "kind": "haiku", "instructions": "x" })).unwrap_err();
        assert!(e.contains("must be one of"), "{e}");
        let e = validate_tool_args(&draft, &json!({ "kind": "memo" })).unwrap_err();
        assert!(e.contains("missing required argument \"instructions\""), "{e}");
        let research = tool_def("deep_research").unwrap();
        assert!(validate_tool_args(&research, &json!({ "question": "q" })).is_ok());
        assert!(validate_tool_args(&research, &json!({ "question": "q", "web": true })).is_ok());
        let e = validate_tool_args(&research, &json!({ "question": "q", "web": "yes" })).unwrap_err();
        assert!(e.contains("must be boolean"), "{e}");
    }

    #[tokio::test]
    async fn deep_research_refuses_a_workspace_scoped_run() {
        let agent = agent_with(vec![]);
        let ctx = ToolRunContext {
            scope_docs: Some(vec!["doc-a".to_string()]),
            ..Default::default()
        };
        let out = agent
            .execute_call(&call("deep_research", json!({ "question": "deposit law" })), &ctx, RunBudget::default(), 0, 0, 0, &ToolRunHooks::default())
            .await;
        assert_eq!(out.status, "error");
        assert!(
            out.result_text.contains("cannot be confined"),
            "{}",
            out.result_text
        );
    }

    #[tokio::test]
    async fn deep_research_runs_the_pipeline_unscoped() {
        // The scripted LLM cannot frame or adjudicate, so the
        // pipeline degrades exactly as it does live: a report whose
        // conclusion states the evidence was insufficient, delivered
        // as an ok tool result — never a crash, never an error.
        let agent = agent_with(vec![]);
        let out = agent
            .execute_call(
                &call("deep_research", json!({ "question": "Is the deposit refundable?" })),
                &ToolRunContext::default(),
                RunBudget::default(),
                0,
                0,
                0,
                &ToolRunHooks::default(),
            )
            .await;
        assert_eq!(out.status, "ok", "{}", out.result_text);
        assert!(out.result_text.contains("DEEP RESEARCH REPORT"), "{}", out.result_text);
        assert!(out.result_text.contains("insufficient"), "{}", out.result_text);
    }

    #[tokio::test]
    async fn draft_document_needs_the_generator_seam() {
        let agent = agent_with(vec![]);
        let out = agent
            .execute_call(
                &call("draft_document", json!({ "kind": "legal_notice", "instructions": "demand the rent" })),
                &ToolRunContext::default(),
                RunBudget::default(),
                0,
                0,
                0,
                &ToolRunHooks::default(),
            )
            .await;
        assert_eq!(out.status, "error");
        assert!(out.result_text.contains("not available in this run"), "{}", out.result_text);
    }

    #[tokio::test]
    async fn draft_is_attached_verbatim_below_the_final_answer() {
        let agent = agent_with(vec![
            "{\"tool\": \"draft_document\", \"args\": {\"kind\": \"legal_notice\", \"instructions\": \"demand the unpaid rent\"}}",
            "{\"final\": \"Here is the notice you asked for.\"}",
        ]);
        let run = agent
            .run_hooked(
                "draft a notice for the unpaid rent",
                &[],
                ToolRunContext::default(),
                RunBudget::default(),
                draft_hooks(),
            )
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert_eq!(run.drafts.len(), 1);
        assert_eq!(run.drafts[0].kind, "legal_notice");
        assert!(
            run.final_report.starts_with("Here is the notice you asked for."),
            "{}",
            run.final_report
        );
        assert!(
            run.final_report.contains("## Draft — Legal notice"),
            "{}",
            run.final_report
        );
        assert!(
            run.final_report.contains("NOTICE TEXT for: demand the unpaid rent"),
            "{}",
            run.final_report
        );
        assert!(run.trace.iter().any(|t| t.tool == "draft_document" && t.status == "ok"));
    }

    // -- Piece 88: harness wiring ------------------------------------

    struct FakeTeam {
        calls: Mutex<Vec<(String, Option<Vec<String>>)>>,
    }

    #[async_trait]
    impl TeamResearcher for FakeTeam {
        async fn run_team(
            &self,
            goal: &str,
            scope_docs: &Option<Vec<String>>,
        ) -> std::result::Result<TeamRunInfo, String> {
            self.calls
                .lock()
                .unwrap()
                .push((goal.to_string(), scope_docs.clone()));
            Ok(TeamRunInfo {
                report: "TEAM REPORT BODY".to_string(),
                citations: Vec::new(),
                tokens_estimate: 77,
                stopped: "finished".to_string(),
                members: vec!["lead · Lead · ok".to_string()],
            })
        }
    }

    fn team_hooks(team: &Arc<FakeTeam>) -> ToolRunHooks {
        ToolRunHooks {
            team_researcher: Some(team.clone() as Arc<dyn TeamResearcher>),
            allow_team_research: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn team_research_runs_through_its_seam_with_the_run_scope() {
        let agent = agent_with(vec![
            "{\"tool\": \"team_research\", \"args\": {\"goal\": \"research delayed possession compensation\"}}",
            "{\"final\": \"Team findings summarised.\"}",
        ]);
        let team = Arc::new(FakeTeam { calls: Mutex::new(Vec::new()) });
        let ctx = ToolRunContext {
            scope_docs: Some(vec!["doc-a".to_string()]),
            ..Default::default()
        };
        let run = agent
            .run_hooked("send the team", &[], ctx, RunBudget::default(), team_hooks(&team))
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        let entry = run.trace.iter().find(|t| t.tool == "team_research").unwrap();
        assert_eq!(entry.status, "ok");
        assert_eq!(entry.tokens_estimate, 77);
        let calls = team.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "research delayed possession compensation");
        assert_eq!(
            calls[0].1,
            Some(vec!["doc-a".to_string()]),
            "the run's Workspace scope must reach the team unchanged"
        );
    }

    #[tokio::test]
    async fn team_research_without_the_seam_is_clean_feedback() {
        let agent = agent_with(vec![]);
        let out = agent
            .execute_call(
                &call("team_research", json!({ "goal": "anything" })),
                &ToolRunContext::default(),
                RunBudget::default(),
                0,
                0,
                0,
                &ToolRunHooks::default(),
            )
            .await;
        assert_eq!(out.status, "error");
        assert!(out.result_text.contains("not available in this run"), "{}", out.result_text);
        // And it is seam-gated in the registry views.
        assert!(!all_tool_names().contains(&"team_research".to_string()));
        assert!(chat_tool_names().contains(&"team_research".to_string()));
    }

    // -- Piece 90: file-operation plugins ----------------------------

    struct FakeCreateProposer {
        calls: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl CreateProposer for FakeCreateProposer {
        async fn propose_create(
            &self,
            title: &str,
            content: &str,
            _format: Option<&str>,
        ) -> std::result::Result<EditProposalInfo, String> {
            self.calls
                .lock()
                .unwrap()
                .push((title.to_string(), content.to_string()));
            Ok(EditProposalInfo {
                edit_id: "op-create-1".to_string(),
                doc_id: String::new(),
                doc_title: title.to_string(),
                instruction: format!("Create a new document titled “{title}”"),
                diff: crate::edits::compute_diff("", content),
                kind: "create".to_string(),
                chunk_count: 0,
                content_preview: content.chars().take(80).collect(),
                auto_applied: None,
            })
        }
    }

    struct FakeDeleteProposer {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DeleteProposer for FakeDeleteProposer {
        async fn propose_delete(&self, doc_id: &str) -> std::result::Result<EditProposalInfo, String> {
            self.calls.lock().unwrap().push(doc_id.to_string());
            if doc_id == "pv-1" {
                return Err("Confidential Vault documents cannot be deleted by the agent".to_string());
            }
            Ok(EditProposalInfo {
                edit_id: "op-delete-1".to_string(),
                doc_id: doc_id.to_string(),
                doc_title: "Tenancy note".to_string(),
                instruction: "Delete this document".to_string(),
                diff: crate::edits::compute_diff("", ""),
                kind: "delete".to_string(),
                chunk_count: 3,
                content_preview: String::new(),
                auto_applied: None,
            })
        }
    }

    struct FakeDocAdmin {
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DocAdmin for FakeDocAdmin {
        async fn rename_document(
            &self,
            doc_id: &str,
            new_title: &str,
            _scope_docs: &Option<Vec<String>>,
        ) -> std::result::Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("rename {doc_id} -> {new_title}"));
            Ok(format!("Renamed “{doc_id}” to “{new_title}”."))
        }
        async fn file_document(
            &self,
            doc_id: &str,
            workspace: &str,
            move_doc: bool,
            _scope_docs: &Option<Vec<String>>,
        ) -> std::result::Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("file {doc_id} -> {workspace} move={move_doc}"));
            Ok(format!("Filed “{doc_id}” into “{workspace}”."))
        }
    }

    fn file_op_hooks(
        create: &Arc<FakeCreateProposer>,
        delete: &Arc<FakeDeleteProposer>,
        admin: &Arc<FakeDocAdmin>,
    ) -> ToolRunHooks {
        ToolRunHooks {
            create_proposer: Some(create.clone() as Arc<dyn CreateProposer>),
            allow_create: true,
            delete_proposer: Some(delete.clone() as Arc<dyn DeleteProposer>),
            allow_delete: true,
            doc_admin: Some(admin.clone() as Arc<dyn DocAdmin>),
            allow_doc_admin: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn file_operations_run_through_their_seams() {
        let agent = agent_with(vec![
            "{\"tool\": \"create_document\", \"args\": {\"title\": \"Harness check note\", \"content\": \"the landlord must give four months' notice\"}}",
            "{\"tool\": \"rename_document\", \"args\": {\"doc_id\": \"doc-a\", \"new_title\": \"Renamed note\"}}",
            "{\"tool\": \"file_document\", \"args\": {\"doc_id\": \"doc-a\", \"workspace\": \"Tenancy\"}}",
            "{\"tool\": \"delete_document\", \"args\": {\"doc_id\": \"doc-b\"}}",
            "{\"final\": \"All four operations handled.\"}",
        ]);
        let create = Arc::new(FakeCreateProposer { calls: Mutex::new(Vec::new()) });
        let delete = Arc::new(FakeDeleteProposer { calls: Mutex::new(Vec::new()) });
        let admin = Arc::new(FakeDocAdmin { calls: Mutex::new(Vec::new()) });
        let run = agent
            .run_hooked(
                "create, rename, file, delete",
                &[],
                ToolRunContext::default(),
                RunBudget::default(),
                file_op_hooks(&create, &delete, &admin),
            )
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        // Proposals of both gated kinds land on the run, in order.
        assert_eq!(run.proposals.len(), 2);
        assert_eq!(run.proposals[0].kind, "create");
        assert_eq!(run.proposals[1].kind, "delete");
        assert_eq!(run.proposals[1].chunk_count, 3);
        for tool in ["create_document", "rename_document", "file_document", "delete_document"] {
            let entry = run.trace.iter().find(|t| t.tool == tool).unwrap_or_else(|| panic!("{tool} traced"));
            assert_eq!(entry.status, "ok", "{tool}: {:?}", entry.error);
        }
        assert_eq!(create.calls.lock().unwrap().len(), 1);
        assert_eq!(delete.calls.lock().unwrap()[0], "doc-b");
        assert_eq!(admin.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn file_operations_without_seams_are_clean_feedback() {
        let agent = agent_with(vec![]);
        for (tool, args) in [
            ("create_document", json!({ "title": "T", "content": "body" })),
            ("delete_document", json!({ "doc_id": "doc-a" })),
            ("rename_document", json!({ "doc_id": "doc-a", "new_title": "X" })),
            ("file_document", json!({ "doc_id": "doc-a", "workspace": "W" })),
        ] {
            let out = agent
                .execute_call(&call(tool, args), &ToolRunContext::default(), RunBudget::default(), 0, 0, 0, &ToolRunHooks::default())
                .await;
            assert_eq!(out.status, "error", "{tool}");
            assert!(out.result_text.contains("not available in this run"), "{tool}: {}", out.result_text);
        }
        // And all four are seam-gated in the registry views.
        for name in ["create_document", "delete_document", "rename_document", "file_document"] {
            assert!(!all_tool_names().contains(&name.to_string()), "{name} out of the default set");
            assert!(chat_tool_names().contains(&name.to_string()), "{name} in the chat set");
        }
    }

    #[tokio::test]
    async fn file_operations_respect_workspace_scope() {
        let agent = agent_with(vec![]);
        let delete = Arc::new(FakeDeleteProposer { calls: Mutex::new(Vec::new()) });
        let admin = Arc::new(FakeDocAdmin { calls: Mutex::new(Vec::new()) });
        let create = Arc::new(FakeCreateProposer { calls: Mutex::new(Vec::new()) });
        let hooks = file_op_hooks(&create, &delete, &admin);
        let ctx = ToolRunContext {
            scope_docs: Some(vec!["doc-a".to_string()]),
            ..Default::default()
        };
        // A delete naming a document outside the scope is refused
        // before the seam is ever reached (the hook pipeline also
        // guards it; either way the proposer sees nothing).
        let out = agent
            .execute_call(&call("delete_document", json!({ "doc_id": "doc-outside" })), &ctx, RunBudget::default(), 0, 0, 0, &hooks)
            .await;
        assert_eq!(out.status, "error");
        assert!(out.result_text.contains("outside this run's Workspace"), "{}", out.result_text);
        assert!(delete.calls.lock().unwrap().is_empty(), "the seam must not be reached out of scope");
        // Same for filing an out-of-scope document.
        let out = agent
            .execute_call(&call("file_document", json!({ "doc_id": "doc-outside", "workspace": "W" })), &ctx, RunBudget::default(), 0, 0, 0, &hooks)
            .await;
        assert_eq!(out.status, "error");
        assert!(admin.calls.lock().unwrap().is_empty());
        // In-scope calls go through.
        let out = agent
            .execute_call(&call("rename_document", json!({ "doc_id": "doc-a", "new_title": "In scope" })), &ctx, RunBudget::default(), 0, 0, 0, &hooks)
            .await;
        assert_eq!(out.status, "ok", "{}", out.result_text);
    }

    // -- Piece 91: single-call execution (the MCP path) ----------------------

    #[tokio::test]
    async fn execute_single_runs_the_mcp_subset_and_refuses_everything_else() {
        let agent = agent_with(vec![]);
        // A read-only plugin executes through the hook pipeline.
        let out = agent.execute_single("read_document", json!({ "doc_id": "doc-a" }), vec!["doc-a".to_string()]).await;
        assert_eq!(out.status, "ok", "{}", out.result_text);
        assert!(out.result_text.contains("security deposit"), "{}", out.result_text);
        let out = agent.execute_single("list_workspace", json!({}), vec!["doc-a".to_string()]).await;
        assert_eq!(out.status, "ok", "{}", out.result_text);
        // Schema validation is the pipeline's, not a re-implementation:
        // a missing required argument is rejected pre-execution.
        let out = agent.execute_single("read_document", json!({}), vec!["doc-a".to_string()]).await;
        assert_eq!(out.status, "error");
        assert!(out.result_text.contains("doc_id"), "{}", out.result_text);
        // Write + spawn + generative plugins are refused at
        // execution level, before any arm runs.
        for tool in ["edit_document", "create_document", "delete_document", "spawn_subagent", "deep_research"] {
            let out = agent.execute_single(tool, json!({ "doc_id": "doc-a", "query": "x", "question": "x" }), vec!["doc-a".to_string()]).await;
            assert_eq!(out.status, "error", "{tool} must be refused");
            assert!(out.result_text.contains("not exposed"), "{tool}: {}", out.result_text);
        }
    }

    // -- Piece 93 (P0): the per-run proposal guard ----------------------------

    #[tokio::test]
    async fn repeated_edit_calls_in_one_run_create_exactly_one_proposal() {
        // The production incident: one instruction re-proposed in
        // different words until the budget died. The guard must
        // turn calls 2..n into feedback and let the run finish.
        let call = "{\"tool\": \"edit_document\", \"args\": {\"doc_id\": \"doc-a\", \"instruction\": \"change 1961 to 1962\"}}";
        let agent = agent_with(vec![call, call, call, "{\"final\": \"One proposal is parked for your approval.\"}"]);
        let proposer = Arc::new(FakeProposer { calls: Mutex::new(Vec::new()) });
        let run = agent
            .run_hooked("change 1961 to 1962", &[], ToolRunContext::default(), RunBudget::default(), edit_hooks(&proposer))
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished", "the run must end with an answer, not a budget death");
        assert_eq!(proposer.calls.lock().unwrap().len(), 1, "exactly one proposal is created");
        assert_eq!(run.proposals.len(), 1);
        let edits: Vec<&ToolTraceEntry> = run.trace.iter().filter(|t| t.tool == "edit_document").collect();
        assert_eq!(edits.len(), 3);
        assert_eq!(edits[0].status, "ok");
        for e in &edits[1..] {
            assert_eq!(e.status, "error");
            assert!(e.error.as_deref().unwrap_or("").contains("already proposed in this run"), "{:?}", e.error);
            assert!(e.error.as_deref().unwrap_or("").contains("edit-1"), "the feedback names the pending proposal: {:?}", e.error);
        }
    }

    // -- Piece 92: profiles + cancellation -----------------------------------

    #[tokio::test]
    async fn research_profile_refuses_edit_document_at_execution() {
        let agent = agent_with(vec![
            "{\"tool\": \"edit_document\", \"args\": {\"doc_id\": \"doc-a\", \"instruction\": \"extend the deposit window\"}}",
            "{\"final\": \"I cannot edit in this profile.\"}",
        ]);
        let proposer = Arc::new(FakeProposer { calls: Mutex::new(Vec::new()) });
        let mut hooks = edit_hooks(&proposer);
        hooks.profile = Some("research".to_string());
        let run = agent
            .run_hooked("extend the deposit window", &[], ToolRunContext::default(), RunBudget::default(), hooks)
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        // The seam was never invoked — the refusal happened before
        // the arm, at admission enforcement.
        assert!(proposer.calls.lock().unwrap().is_empty(), "no proposal may be created under the research profile");
        assert!(run.proposals.is_empty());
        let entry = run.trace.iter().find(|t| t.tool == "edit_document").expect("refusal is traced");
        assert_eq!(entry.status, "error");
        assert!(entry.error.as_deref().unwrap_or("").contains("not admitted"), "{:?}", entry.error);
        assert!(entry.error.as_deref().unwrap_or("").contains("research"), "{:?}", entry.error);
    }

    #[tokio::test]
    async fn full_profile_still_admits_edit_document() {
        let agent = agent_with(vec![
            "{\"tool\": \"edit_document\", \"args\": {\"doc_id\": \"doc-a\", \"instruction\": \"extend the deposit window\"}}",
            "{\"final\": \"Proposed.\"}",
        ]);
        let proposer = Arc::new(FakeProposer { calls: Mutex::new(Vec::new()) });
        let mut hooks = edit_hooks(&proposer);
        hooks.profile = Some("full".to_string());
        let run = agent
            .run_hooked("extend the deposit window", &[], ToolRunContext::default(), RunBudget::default(), hooks)
            .await
            .unwrap();
        assert_eq!(run.proposals.len(), 1, "the full profile keeps the historic behavior");
    }

    #[tokio::test]
    async fn cancellation_stops_the_loop_between_steps() {
        let agent = agent_with(vec![
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q1\"}}",
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"q2\"}}",
            "{\"final\": \"never reached\"}",
        ]);
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag2 = flag.clone();
        // The user hits Stop the moment the first result lands.
        let sink: ToolEventSink = Arc::new(move |ev| {
            if matches!(ev, ToolLoopEvent::ToolResult { .. }) {
                flag2.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let hooks = ToolRunHooks {
            sink: Some(sink),
            cancel: Some(flag),
            ..Default::default()
        };
        let run = agent
            .run_hooked("search twice", &[], ToolRunContext::default(), RunBudget::default(), hooks)
            .await
            .unwrap();
        assert_eq!(run.stopped, "cancelled");
        assert_eq!(
            run.trace.iter().filter(|t| t.tool == "vault_search").count(),
            1,
            "exactly the in-flight call completed; the loop stopped before the next step"
        );
        assert!(run.final_report.contains("stopped by the user"), "{}", run.final_report);
    }

    struct RejectVaultHook;

    impl crate::harness::PreExecuteHook for RejectVaultHook {
        fn name(&self) -> &'static str {
            "reject_vault"
        }
        fn check(&self, ctx: &crate::harness::ToolCallContext) -> std::result::Result<(), String> {
            if ctx.tool == "vault_search" {
                Err("vault_search is disabled by policy for this run".to_string())
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn a_rejecting_hook_feeds_back_and_the_loop_survives() {
        let agent = agent_with(vec![
            "{\"tool\": \"vault_search\", \"args\": {\"query\": \"tenancy deposit\"}}",
            "{\"final\": \"Recovered after the hook rejection.\"}",
        ]);
        let trace_hook = Arc::new(crate::harness::TraceRecordHook::new());
        let records = trace_hook.records.clone();
        agent.set_hook_pipeline(crate::harness::HookPipeline::new(
            vec![
                Arc::new(crate::harness::SchemaValidationHook),
                Arc::new(RejectVaultHook),
            ],
            vec![trace_hook],
        ));
        let run = agent
            .run("deposit rules", &[], ToolRunContext::default(), RunBudget::default())
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert_eq!(run.final_report, "Recovered after the hook rejection.");
        let entry = run.trace.iter().find(|t| t.tool == "vault_search").unwrap();
        assert_eq!(entry.status, "error");
        assert!(
            entry.error.as_deref().unwrap().contains("disabled by policy"),
            "{:?}",
            entry.error
        );
        // The post-execute hook observed the completed (rejected)
        // call as an error record.
        let seen = records.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].tool, "vault_search");
        assert_eq!(seen[0].status, "error");
    }

    #[test]
    fn prompt_assembly_includes_only_admitted_plugin_schemas() {
        let agent = agent_with(vec![]);
        let ctx = ToolRunContext::default();
        let prompt = agent.system_prompt(&["vault_search".to_string()], &ctx, &[]);
        assert!(prompt.contains("autonomous legal-research agent with tools"));
        assert!(prompt.contains("- vault_search:"));
        // A plugin that is not admitted contributes no schema.
        assert!(!prompt.contains("- deep_research:"));
        assert!(!prompt.contains("- team_research:"));
        assert!(!prompt.contains("- edit_document:"));
        let full = agent.system_prompt(&chat_tool_names(), &ctx, &[]);
        assert!(full.contains("- team_research:"));
        assert!(full.contains("- edit_document:"));
        // Section order: base, tools, scope.
        let base_at = full.find("autonomous legal-research agent").unwrap();
        let tools_at = full.find("TOOLS:").unwrap();
        let scope_at = full.find("This run may use the corpus").unwrap();
        assert!(base_at < tools_at && tools_at < scope_at);
    }

    // -- Piece 94: the export seam ---------------------------------------

    /// Records every export request; stands in for the server's
    /// export store.
    struct FakeExporter {
        calls: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl DocumentExporter for FakeExporter {
        async fn export_document(
            &self,
            doc_id: &str,
            format: &str,
        ) -> std::result::Result<ExportInfo, String> {
            self.calls
                .lock()
                .unwrap()
                .push((doc_id.to_string(), format.to_string()));
            let ext = match format {
                "original" => "rtf",
                other => other,
            };
            Ok(ExportInfo {
                id: "export-1".to_string(),
                doc_id: doc_id.to_string(),
                doc_title: "Tenancy note".to_string(),
                format: format.to_string(),
                filename: format!("Tenancy-note.{ext}"),
            })
        }
    }

    fn export_hooks(exporter: &Arc<FakeExporter>) -> ToolRunHooks {
        ToolRunHooks {
            document_exporter: Some(exporter.clone() as Arc<dyn DocumentExporter>),
            allow_export: true,
            ..Default::default()
        }
    }

    #[test]
    fn export_document_schema_and_registry_views() {
        let def = tool_def("export_document").unwrap();
        assert!(validate_tool_args(&def, &json!({ "doc_id": "doc-1" })).is_ok(), "format defaults to pdf");
        assert!(validate_tool_args(&def, &json!({ "doc_id": "doc-1", "format": "docx" })).is_ok());
        assert!(validate_tool_args(&def, &json!({ "doc_id": "doc-1", "format": "original" })).is_ok());
        let e = validate_tool_args(&def, &json!({ "doc_id": "doc-1", "format": "epub" })).unwrap_err();
        assert!(e.contains("must be one of"), "{e}");
        let e = validate_tool_args(&def, &json!({ "format": "pdf" })).unwrap_err();
        assert!(e.contains("missing required argument \"doc_id\""), "{e}");
        // Seam-gated like every other server-backed tool: out of
        // the default set, in the chat set.
        assert!(!all_tool_names().contains(&"export_document".to_string()));
        assert!(chat_tool_names().contains(&"export_document".to_string()));
        // The manifest: export seam, top-level only, confined.
        let reg = crate::harness::registry();
        let m = reg.get("export_document").expect("export_document plugin registered");
        assert_eq!(m.seam, Some(crate::harness::Seam::Export));
        assert!(!m.in_default_set);
        assert!(!m.subagent_allowed);
        assert_eq!(m.scope, crate::harness::ScopeBehavior::Confined);
        assert!(!reg.mcp_admits("export_document"), "exports are not an MCP surface");
    }

    #[tokio::test]
    async fn export_document_runs_through_its_seam_and_lands_on_the_run() {
        let agent = agent_with(vec![
            "{\"tool\": \"export_document\", \"args\": {\"doc_id\": \"doc-a\", \"format\": \"pdf\"}}",
            "{\"final\": \"The PDF is attached below.\"}",
        ]);
        let exporter = Arc::new(FakeExporter { calls: Mutex::new(Vec::new()) });
        let events: Arc<Mutex<Vec<ToolLoopEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_events = events.clone();
        let mut hooks = export_hooks(&exporter);
        hooks.sink = Some(Arc::new(move |ev| sink_events.lock().unwrap().push(ev)));
        let run = agent
            .run_hooked("give me the PDF of the tenancy note", &[], ToolRunContext::default(), RunBudget::default(), hooks)
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert_eq!(exporter.calls.lock().unwrap().as_slice(), &[("doc-a".to_string(), "pdf".to_string())]);
        assert_eq!(run.exports.len(), 1);
        assert_eq!(run.exports[0].id, "export-1");
        assert_eq!(run.exports[0].format, "pdf");
        assert_eq!(run.exports[0].filename, "Tenancy-note.pdf");
        let entry = run.trace.iter().find(|t| t.tool == "export_document").expect("export traced");
        assert_eq!(entry.status, "ok");
        // The live stream saw the export as its own event.
        let evs = events.lock().unwrap();
        let created = evs
            .iter()
            .find_map(|e| match e {
                ToolLoopEvent::ExportCreated { export } => Some(export),
                _ => None,
            })
            .expect("an export_created event");
        assert_eq!(created.id, "export-1");
        assert_eq!(created.doc_title, "Tenancy note");
    }

    #[tokio::test]
    async fn export_document_defaults_to_pdf_and_fails_cleanly_without_the_seam() {
        let agent = agent_with(vec![]);
        let exporter = Arc::new(FakeExporter { calls: Mutex::new(Vec::new()) });
        let out = agent
            .execute_call(&call("export_document", json!({ "doc_id": "doc-a" })), &ToolRunContext::default(), RunBudget::default(), 0, 0, 0, &export_hooks(&exporter))
            .await;
        assert_eq!(out.status, "ok", "{}", out.result_text);
        assert_eq!(exporter.calls.lock().unwrap().as_slice(), &[("doc-a".to_string(), "pdf".to_string())], "no format arg defaults to pdf");
        assert_eq!(out.exports.len(), 1);
        assert!(out.result_text.contains("attached under your final answer"), "{}", out.result_text);
        // Without the seam the call is clean feedback, never a panic.
        let out = agent
            .execute_call(&call("export_document", json!({ "doc_id": "doc-a", "format": "rtf" })), &ToolRunContext::default(), RunBudget::default(), 0, 0, 0, &ToolRunHooks::default())
            .await;
        assert_eq!(out.status, "error");
        assert!(out.result_text.contains("not available in this run"), "{}", out.result_text);
    }

    #[tokio::test]
    async fn export_document_respects_workspace_scope() {
        let agent = agent_with(vec![]);
        let exporter = Arc::new(FakeExporter { calls: Mutex::new(Vec::new()) });
        let hooks = export_hooks(&exporter);
        let ctx = ToolRunContext {
            scope_docs: Some(vec!["doc-a".to_string()]),
            ..Default::default()
        };
        let out = agent
            .execute_call(&call("export_document", json!({ "doc_id": "doc-outside", "format": "pdf" })), &ctx, RunBudget::default(), 0, 0, 0, &hooks)
            .await;
        assert_eq!(out.status, "error");
        assert!(out.result_text.contains("outside this run's Workspace"), "{}", out.result_text);
        assert!(exporter.calls.lock().unwrap().is_empty(), "the seam must not be reached out of scope");
        let out = agent
            .execute_call(&call("export_document", json!({ "doc_id": "doc-a", "format": "docx" })), &ctx, RunBudget::default(), 0, 0, 0, &hooks)
            .await;
        assert_eq!(out.status, "ok", "{}", out.result_text);
    }

    #[tokio::test]
    async fn research_profile_keeps_export_document() {
        // Export is read-class (Piece 94): a Research-profile chat
        // run still hands over files, unlike the write plugins the
        // profile refuses (Piece 92's edit refusal test above).
        let agent = agent_with(vec![
            "{\"tool\": \"export_document\", \"args\": {\"doc_id\": \"doc-a\", \"format\": \"rtf\"}}",
            "{\"final\": \"The RTF is attached below.\"}",
        ]);
        let exporter = Arc::new(FakeExporter { calls: Mutex::new(Vec::new()) });
        let mut hooks = export_hooks(&exporter);
        hooks.profile = Some("research".to_string());
        let run = agent
            .run_hooked("export the note as RTF", &[], ToolRunContext::default(), RunBudget::default(), hooks)
            .await
            .unwrap();
        assert_eq!(run.stopped, "finished");
        assert_eq!(run.exports.len(), 1);
        assert_eq!(run.exports[0].format, "rtf");
    }
}
