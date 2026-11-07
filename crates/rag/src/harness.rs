//! Agent harness (Piece 88) — the plugin / hook / session layer
//! under the tool loop, porting the DeepSeek Harness architecture
//! (github.com/deepseek-ai/deepseek-harness, MIT) to Rust patterns.
//! Only the architecture is ported — plugin manifests, a guarded
//! execution pipeline, an append-only session log — no TypeScript
//! code. (The similarly named harness/harness repository is a Go
//! CI/CD platform and has nothing to do with this module.)
//!
//! DeepSeek Harness's core ideas, mapped onto what already exists
//! here (Piece 84's registry and loop are NOT rebuilt — they are
//! re-expressed through this layer):
//!
//! - **Everything is a plugin.** Every tool the loop can call
//!   registers as a [`PluginManifest`]: id, description, JSON
//!   schema, an admission class (which run audiences may be offered
//!   it, and which seam a top-level run must carry), and its scope
//!   behaviour. [`HarnessRegistry::admitted_names`] is the one
//!   place that computes a run's tool set — the Piece 84/86/87
//!   admission rules (seam tools top-level only, sub-agents get a
//!   subset minus spawn and minus every seam tool) live here as
//!   data, not as scattered conditionals.
//! - **Guarded tool pipeline.** Tool execution runs through
//!   registered pre-execute hooks (schema validation, budget
//!   guard, Workspace-scope guard) and post-execute hooks (trace
//!   recording, citation capture), the `tools/pre-execute →
//!   execute → tools/post-execute` waterfall. A pre-hook rejection
//!   is returned to the caller as a tool error and fed back to the
//!   model — it never crashes the loop.
//! - **Session log is the source of truth.** A chat thread keeps
//!   an append-only [`SessionEvent`] log beside its messages;
//!   [`derive_context`] projects the model-visible conversation
//!   from that log (DeepSeek's "model-visible means logged").
//!   Approval outcomes are events, so a decided edit enters the
//!   model's context as a fact of the log — the Piece 86
//!   decided-edit injection, expressed as a projection.
//! - **Prompt assembly.** The loop's system prompt is assembled
//!   from named, ordered sections ([`PromptAssembler`]): base
//!   instructions, the admitted plugins' schemas, the scope note,
//!   an approved plan, standing instructions. A plugin that is not
//!   admitted contributes no schema — its section is absent.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tools::{tool_def, ToolDef};

// ---------------------------------------------------------------------------
// Plugin manifests + admission
// ---------------------------------------------------------------------------

/// Which seam a top-level run must carry before a plugin is
/// offered to it (the Piece 86/87 seam gates, named).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seam {
    Edit,
    Draft,
    Analyze,
    Workflow,
    Team,
    /// Piece 90: create-a-new-document proposals.
    Create,
    /// Piece 90: delete-a-document proposals.
    Delete,
    /// Piece 90: direct document administration (rename, filing).
    DocAdmin,
    /// Piece 94: document export (downloadable file hand-over).
    Export,
}

impl Seam {
    pub fn key(&self) -> &'static str {
        match self {
            Seam::Edit => "edit",
            Seam::Draft => "draft",
            Seam::Analyze => "analyze",
            Seam::Workflow => "workflow",
            Seam::Team => "team",
            Seam::Create => "create",
            Seam::Delete => "delete",
            Seam::DocAdmin => "doc_admin",
            Seam::Export => "export",
        }
    }
}

/// How a plugin treats a run's Workspace scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeBehavior {
    /// Retrieval/execution is confined to the scope when one is set.
    Confined,
    /// Runs whole-vault; a scoped run is refused (fed back).
    RefusesScoped,
    /// The scope is handed to the seam, which enforces it.
    SeamEnforced,
    /// Scope does not apply (e.g. spawning, which inherits it).
    Inherits,
}

/// One registered plugin: a tool, described for admission and
/// prompt assembly. The execution engine stays where it always
/// was (the loop's match arms and the server seams); the manifest
/// is the harness's view of it.
#[derive(Debug, Clone)]
pub struct PluginManifest {
    pub id: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    /// Offered to a plain top-level run with no seams (the Piece 84
    /// default set).
    pub in_default_set: bool,
    /// The seam a top-level run must carry to be offered this
    /// plugin; `None` = no seam needed.
    pub seam: Option<Seam>,
    /// A sub-agent may be offered this plugin. Always false for
    /// seam plugins and for `spawn_subagent` itself.
    pub subagent_allowed: bool,
    pub scope: ScopeBehavior,
}

/// The audience a run's tool set is computed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunAudience {
    /// A top-level run: the default set plus the seam plugins
    /// whose seams the run actually carries.
    TopLevel,
    /// A sub-agent: the sub-agent subset only — no spawn, no seam
    /// plugins, regardless of what the parent carries.
    SubAgent,
}

/// The harness registry: the canonical plugin list, in prompt
/// order (the same order the registry has always rendered in).
pub struct HarnessRegistry {
    plugins: Vec<PluginManifest>,
}

fn manifest(def: ToolDef, display_name: &'static str, in_default_set: bool, seam: Option<Seam>, subagent_allowed: bool, scope: ScopeBehavior) -> PluginManifest {
    PluginManifest {
        id: def.name,
        display_name,
        description: def.description,
        input_schema: def.input_schema,
        in_default_set,
        seam,
        subagent_allowed,
        scope,
    }
}

/// Piece 91 — the MCP surface: the read-only harness plugins an
/// external MCP client may call. Every entry is a Default-class
/// plugin whose arm runs on the query/catalog services alone —
/// no write seam exists for any of them. `web_research` qualifies
/// because its arm runs on `QueryService::query_with_web`, and
/// `graph_query` on `QueryService::query_opts`, both reachable
/// from the server's shared services. Deliberately NOT here:
/// `spawn_subagent` (agent spawning over MCP makes no sense and
/// could recurse) and every write/generative plugin
/// (edit/create/delete/rename/file/draft/workflow/team/analyze/
/// deep_research, and export_document — a download hand-over is
/// a chat surface, not an MCP one) — the vault is read-only
/// over MCP.
pub const MCP_PLUGINS: &[&str] = &[
    "vault_search",
    "read_document",
    "list_workspace",
    "graph_query",
    "web_research",
];

/// Build the registry from the canonical tool definitions, so a
/// plugin's schema/description can never drift from the
/// definition the validator and the prompt have always used.
pub fn build_registry() -> HarnessRegistry {
    let mut plugins = Vec::new();
    for def in crate::tools::tool_defs() {
        let m = match def.name {
            "vault_search" => manifest(def, "Vault search", true, None, true, ScopeBehavior::Confined),
            "read_document" => manifest(def, "Read document", true, None, true, ScopeBehavior::Confined),
            "list_workspace" => manifest(def, "List workspace", true, None, true, ScopeBehavior::Confined),
            "web_research" => manifest(def, "Web research", true, None, true, ScopeBehavior::Confined),
            "deep_research" => manifest(def, "Deep research", true, None, true, ScopeBehavior::RefusesScoped),
            "graph_query" => manifest(def, "Graph query", true, None, true, ScopeBehavior::Confined),
            "spawn_subagent" => manifest(def, "Spawn sub-agent", true, None, false, ScopeBehavior::Inherits),
            "edit_document" => manifest(def, "Edit document", false, Some(Seam::Edit), false, ScopeBehavior::Confined),
            "draft_document" => manifest(def, "Draft document", false, Some(Seam::Draft), false, ScopeBehavior::SeamEnforced),
            "analyze_documents" => manifest(def, "Analyse documents", false, Some(Seam::Analyze), false, ScopeBehavior::SeamEnforced),
            "run_workflow" => manifest(def, "Run workflow", false, Some(Seam::Workflow), false, ScopeBehavior::SeamEnforced),
            "team_research" => manifest(def, "Research team", false, Some(Seam::Team), false, ScopeBehavior::SeamEnforced),
            "create_document" => manifest(def, "Create document", false, Some(Seam::Create), false, ScopeBehavior::SeamEnforced),
            "delete_document" => manifest(def, "Delete document", false, Some(Seam::Delete), false, ScopeBehavior::Confined),
            "rename_document" => manifest(def, "Rename document", false, Some(Seam::DocAdmin), false, ScopeBehavior::Confined),
            "file_document" => manifest(def, "File document", false, Some(Seam::DocAdmin), false, ScopeBehavior::Confined),
            "export_document" => manifest(def, "Export document", false, Some(Seam::Export), false, ScopeBehavior::Confined),
            _ => manifest(def, "Tool", true, None, true, ScopeBehavior::Confined),
        };
        plugins.push(m);
    }
    HarnessRegistry { plugins }
}

/// The process-wide registry (built once; manifests are static).
pub fn registry() -> &'static HarnessRegistry {
    static REG: std::sync::OnceLock<HarnessRegistry> = std::sync::OnceLock::new();
    REG.get_or_init(build_registry)
}

impl HarnessRegistry {
    pub fn plugins(&self) -> &[PluginManifest] {
        &self.plugins
    }

    pub fn get(&self, id: &str) -> Option<&PluginManifest> {
        self.plugins.iter().find(|p| p.id == id)
    }

    /// The tool names admitted for one run. `seams` lists the seam
    /// keys the run carries (e.g. `"edit"` when an edit proposer
    /// is attached and allowed). This is the ONLY computation of a
    /// run's tool set: the Piece 84 default set, the Piece 86/87
    /// seam gates, and the sub-agent subset all come from here.
    pub fn admitted_names(&self, audience: RunAudience, seams: &[&str]) -> Vec<String> {
        self.plugins
            .iter()
            .filter(|p| match audience {
                RunAudience::TopLevel => {
                    p.in_default_set
                        || p.seam.map(|s| seams.contains(&s.key())).unwrap_or(false)
                }
                RunAudience::SubAgent => p.subagent_allowed,
            })
            .map(|p| p.id.to_string())
            .collect()
    }

    /// May a sub-agent be offered this plugin at all? (The spawn
    /// arm's subset filter, as a registry question.)
    pub fn subagent_may_use(&self, id: &str) -> bool {
        self.get(id).map(|p| p.subagent_allowed).unwrap_or(false)
    }

    /// Piece 91 — manifests for the MCP surface ([`MCP_PLUGINS`]).
    pub fn mcp_manifests(&self) -> Vec<&PluginManifest> {
        self.plugins.iter().filter(|p| MCP_PLUGINS.contains(&p.id)).collect()
    }

    /// Is `id` exposed over MCP?
    pub fn mcp_admits(&self, id: &str) -> bool {
        MCP_PLUGINS.contains(&id)
    }
}

// ---------------------------------------------------------------------------
// Agent profiles (Piece 92) — composition layers over the registry
// ---------------------------------------------------------------------------

/// The named agent profiles, selectable per chat thread. A
/// profile is an admission FILTER over the registry-computed
/// tool set for a run: it can only remove plugins, never add
/// one — a profile can never grant a sub-agent a seam plugin,
/// and the Research profile removes the write plugins at the
/// registry level (the loop refuses them at execution, not just
/// in the prompt).
pub const PROFILE_FULL: &str = "full";
pub const PROFILE_RESEARCH: &str = "research";
pub const PROFILE_DRAFTING: &str = "drafting";

/// Normalize a user-supplied profile key; unknown keys fall back
/// to `full` (the historic behavior).
pub fn normalize_profile(key: Option<&str>) -> &'static str {
    match key.map(|k| k.trim().to_ascii_lowercase()).as_deref() {
        Some("research") => PROFILE_RESEARCH,
        Some("drafting") | Some("drafting_files") | Some("drafting & files") => PROFILE_DRAFTING,
        _ => PROFILE_FULL,
    }
}

/// The plugins the Research profile keeps: search/read/research/
/// team/graph only — no write plugin survives this filter.
/// `export_document` stays (Piece 94): handing the user a file of
/// a document they can already read is a read-class action.
const RESEARCH_PROFILE_PLUGINS: &[&str] = &[
    "vault_search",
    "read_document",
    "list_workspace",
    "web_research",
    "deep_research",
    "graph_query",
    "team_research",
    "spawn_subagent",
    "export_document",
];

/// The plugins the Drafting & files profile keeps: drafting and
/// the file operations, plus the read tools they depend on.
const DRAFTING_PROFILE_PLUGINS: &[&str] = &[
    "draft_document",
    "edit_document",
    "create_document",
    "delete_document",
    "rename_document",
    "file_document",
    "read_document",
    "list_workspace",
    "vault_search",
];

/// Apply a profile to a registry-computed admission set. The
/// result is always a subset of the input (a profile narrows;
/// it never widens).
pub fn profile_admitted(profile: &str, admitted: &[String]) -> Vec<String> {
    let keep: &[&str] = match profile {
        PROFILE_RESEARCH => RESEARCH_PROFILE_PLUGINS,
        PROFILE_DRAFTING => DRAFTING_PROFILE_PLUGINS,
        _ => return admitted.to_vec(),
    };
    admitted.iter().filter(|n| keep.contains(&n.as_str())).cloned().collect()
}

// ---------------------------------------------------------------------------
// Hook pipeline — tools/pre-execute → execute → tools/post-execute
// ---------------------------------------------------------------------------

/// Everything a pre-execute hook may judge a call by.
#[derive(Debug, Clone)]
pub struct ToolCallContext {
    pub tool: String,
    pub args: Value,
    /// The run's Workspace document ids; `None` = whole vault.
    pub scope_docs: Option<Vec<String>>,
    /// Calls already completed in this run.
    pub steps_done: usize,
    /// Estimated tokens already spent in this run.
    pub tokens_so_far: u64,
    pub max_steps: Option<usize>,
    pub max_tokens: Option<u64>,
}

/// A pre-execute hook: `Err(message)` rejects the call; the
/// message is fed back to the model as the tool result.
pub trait PreExecuteHook: Send + Sync {
    fn name(&self) -> &'static str;
    fn check(&self, ctx: &ToolCallContext) -> Result<(), String>;
}

/// A post-execute hook: observes every completed call (ok or
/// error) after execution. Observation never fails the run.
pub trait PostExecuteHook: Send + Sync {
    fn name(&self) -> &'static str;
    fn observe(&self, record: &ToolCallRecord);
}

/// The completed-call record post-hooks observe — the same facts
/// the run trace persists.
#[derive(Debug, Clone)]
pub struct ToolCallRecord {
    pub tool: String,
    pub args_digest: String,
    /// ok | error
    pub status: String,
    pub error: Option<String>,
    pub result_chars: usize,
    pub tokens_estimate: u64,
    pub duration_ms: u64,
    pub citations: usize,
}

/// Schema validation as a hook (the Piece 84 validator, wired
/// into the pipeline — the same function, the same messages).
pub struct SchemaValidationHook;

impl PreExecuteHook for SchemaValidationHook {
    fn name(&self) -> &'static str {
        "schema_validation"
    }
    fn check(&self, ctx: &ToolCallContext) -> Result<(), String> {
        match tool_def(&ctx.tool) {
            Some(def) => crate::tools::validate_tool_args(&def, &ctx.args),
            None => Ok(()), // unknown tools are the executor's error, not a hook's
        }
    }
}

/// Budget guard: a call may not START once the run's step or
/// token budget is already spent. A run always makes its first
/// call (a cap is not a veto — the loop's own semantics).
pub struct BudgetGuardHook;

impl PreExecuteHook for BudgetGuardHook {
    fn name(&self) -> &'static str {
        "budget_guard"
    }
    fn check(&self, ctx: &ToolCallContext) -> Result<(), String> {
        if ctx.steps_done == 0 {
            return Ok(());
        }
        if let Some(cap) = ctx.max_steps {
            if ctx.steps_done >= cap {
                return Err(format!(
                    "the run's step budget ({cap}) is already spent — no further tool calls; answer from the findings so far"
                ));
            }
        }
        if let Some(cap) = ctx.max_tokens {
            if ctx.tokens_so_far >= cap {
                return Err(format!(
                    "the run's token budget ({cap}) is already spent — no further tool calls; answer from the findings so far"
                ));
            }
        }
        Ok(())
    }
}

/// Workspace-scope guard: the hard confinement rules that used to
/// live inside individual execution arms, as one pipeline gate —
/// a scoped run's `read_document` / `edit_document` may only name
/// documents inside the scope, and a whole-vault plugin
/// (`deep_research`) refuses a scoped run. Messages match the
/// arms' original wording exactly; the arms keep their own checks
/// as a second line of defence.
pub struct WorkspaceScopeHook;

impl PreExecuteHook for WorkspaceScopeHook {
    fn name(&self) -> &'static str {
        "workspace_scope"
    }
    fn check(&self, ctx: &ToolCallContext) -> Result<(), String> {
        let Some(scope) = &ctx.scope_docs else {
            return Ok(());
        };
        let in_scope = |doc_id: &str| scope.iter().any(|d| d == doc_id);
        match ctx.tool.as_str() {
            "read_document" => {
                let doc_id = ctx.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                if !in_scope(doc_id) {
                    return Err(format!(
                        "document {doc_id} is outside this run's Workspace — a tool run can only read documents inside its scope; use list_workspace to see what is available"
                    ));
                }
            }
            "edit_document" => {
                let doc_id = ctx.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                if !in_scope(doc_id) {
                    return Err(format!(
                        "document {doc_id} is outside this run's Workspace — edits can only be proposed for documents inside the run's scope; use list_workspace to see what is available"
                    ));
                }
            }
            // Piece 90: the file operations that name a document
            // are confined exactly like reads and edits.
            "delete_document" => {
                let doc_id = ctx.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                if !in_scope(doc_id) {
                    return Err(format!(
                        "document {doc_id} is outside this run's Workspace — deletions can only be proposed for documents inside the run's scope; use list_workspace to see what is available"
                    ));
                }
            }
            "rename_document" => {
                let doc_id = ctx.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                if !in_scope(doc_id) {
                    return Err(format!(
                        "document {doc_id} is outside this run's Workspace — documents can only be renamed inside the run's scope; use list_workspace to see what is available"
                    ));
                }
            }
            "file_document" => {
                let doc_id = ctx.args.get("doc_id").and_then(|v| v.as_str()).unwrap_or("");
                if !in_scope(doc_id) {
                    return Err(format!(
                        "document {doc_id} is outside this run's Workspace — only documents inside the run's scope can be filed from here; use list_workspace to see what is available"
                    ));
                }
            }
            "deep_research" => {
                return Err(
                    "deep_research runs over the whole vault and cannot be confined to this run's Workspace — use vault_search or graph_query for a Workspace-scoped question, or run the research from an unscoped chat"
                        .to_string(),
                );
            }
            _ => {}
        }
        Ok(())
    }
}

/// Post-hook: records every completed call into a shared trace
/// sink (the run store persists the loop's own trace; this is the
/// pipeline-level record hooks and tests observe).
pub struct TraceRecordHook {
    pub records: Arc<Mutex<Vec<ToolCallRecord>>>,
}

impl TraceRecordHook {
    pub fn new() -> Self {
        Self {
            records: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Default for TraceRecordHook {
    fn default() -> Self {
        Self::new()
    }
}

impl PostExecuteHook for TraceRecordHook {
    fn name(&self) -> &'static str {
        "trace_record"
    }
    fn observe(&self, record: &ToolCallRecord) {
        if let Ok(mut v) = self.records.lock() {
            v.push(record.clone());
        }
    }
}

/// Post-hook: counts the citations completed calls produced.
pub struct CitationCaptureHook {
    pub total: Arc<Mutex<usize>>,
}

impl CitationCaptureHook {
    pub fn new() -> Self {
        Self {
            total: Arc::new(Mutex::new(0)),
        }
    }
}

impl Default for CitationCaptureHook {
    fn default() -> Self {
        Self::new()
    }
}

impl PostExecuteHook for CitationCaptureHook {
    fn name(&self) -> &'static str {
        "citation_capture"
    }
    fn observe(&self, record: &ToolCallRecord) {
        if let Ok(mut t) = self.total.lock() {
            *t += record.citations;
        }
    }
}

/// The pipeline a run executes through: ordered pre-hooks (the
/// first rejection wins) and post-hooks (all observe).
pub struct HookPipeline {
    pub pre: Vec<Arc<dyn PreExecuteHook>>,
    pub post: Vec<Arc<dyn PostExecuteHook>>,
}

impl HookPipeline {
    pub fn new(pre: Vec<Arc<dyn PreExecuteHook>>, post: Vec<Arc<dyn PostExecuteHook>>) -> Self {
        Self { pre, post }
    }

    /// Run the pre-execute waterfall; the first rejection is the
    /// call's error.
    pub fn pre_execute(&self, ctx: &ToolCallContext) -> Result<(), String> {
        for hook in &self.pre {
            hook.check(ctx)?;
        }
        Ok(())
    }

    /// Run every post-execute hook over a completed call.
    pub fn post_execute(&self, record: &ToolCallRecord) {
        for hook in &self.post {
            hook.observe(record);
        }
    }
}

/// The standard pipeline wired into the tool loop: schema →
/// budget → scope before execution; trace + citations after.
pub fn default_pipeline() -> HookPipeline {
    HookPipeline::new(
        vec![
            Arc::new(SchemaValidationHook),
            Arc::new(BudgetGuardHook),
            Arc::new(WorkspaceScopeHook),
        ],
        vec![
            Arc::new(TraceRecordHook::new()),
            Arc::new(CitationCaptureHook::new()),
        ],
    )
}

// ---------------------------------------------------------------------------
// Session event log + context projection
// ---------------------------------------------------------------------------

/// One durable fact in a chat thread's append-only session log.
/// Model-visible context is DERIVED from these events
/// ([`derive_context`]) — an outcome that is not logged (an edit
/// decision, say) cannot enter the model's context.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    TurnStart {
        goal: String,
    },
    UserMessage {
        text: String,
    },
    StepStart {
        n: usize,
    },
    AssistantMessage {
        text: String,
    },
    ToolCall {
        n: usize,
        tool: String,
        args_digest: String,
    },
    ToolResult {
        n: usize,
        tool: String,
        /// ok | error
        status: String,
        summary: String,
    },
    ApprovalRequired {
        edit_id: String,
        doc_id: String,
        doc_title: String,
        instruction: String,
    },
    ApprovalDecided {
        edit_id: String,
        doc_title: String,
        /// approved | rejected
        decision: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u64>,
    },
    /// A create/delete file-operation proposal was parked
    /// (Piece 90) — the create/delete sibling of
    /// [`SessionEvent::ApprovalRequired`].
    FileOpRequired {
        op_id: String,
        /// create | delete
        kind: String,
        doc_id: String,
        doc_title: String,
        instruction: String,
    },
    /// A create/delete proposal was decided (Piece 90). Decided
    /// file operations are facts the model must never lose — the
    /// Piece 91 compaction summary preserves them verbatim.
    FileOpDecided {
        op_id: String,
        /// create | delete
        kind: String,
        doc_title: String,
        /// approved | rejected
        decision: String,
        /// create + approved: the new document's id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_doc_id: Option<String>,
    },
    /// Piece 91 — older turns folded into an extractive summary
    /// when the projected context exceeded the budget. `covered`
    /// counts the events this summary replaced. The summary always
    /// preserves every decided approval / file operation from the
    /// folded range (the Piece 86 stale-context lesson: a decided
    /// edit or create must never be lost to compaction).
    Compaction {
        summary: String,
        covered: usize,
    },
    /// Piece 92 — a failed attempt (a tool call that errored, a
    /// model call that failed) recorded durably in the log but
    /// EXCLUDED from [`derive_context`]: the log remembers what
    /// was tried; the model is not re-fed its own failures as
    /// conversation history (DeepSeek Harness attempt records).
    Attempt {
        /// The tool that failed, or "" for a model-call failure.
        tool: String,
        message: String,
    },
    /// Piece 93 — the user granted auto-approval for one
    /// proposal class in this thread ("Approve & don't ask again
    /// in this thread"). Grants are thread-scoped, live only in
    /// this log, and are only ever created by that explicit tap.
    ApprovalGrant {
        /// edit | create | delete
        class: String,
    },
    /// Piece 93 — a thread grant was revoked from the panel;
    /// later proposals of that class ask again.
    ApprovalGrantRevoked {
        class: String,
    },
    /// Piece 93 — a proposal was auto-applied under a thread
    /// grant (its decided event follows through the normal
    /// decision sync, like any approval).
    ProposalAutoApplied {
        edit_id: String,
        /// edit | create | delete
        kind: String,
        doc_title: String,
    },
    /// Piece 94 — a document was exported for the user as a
    /// downloadable file (an `export_document` call). Durable so
    /// the fact (and the download chip, which the chat resolves
    /// from the message's export ids) survives the thread.
    DocumentExported {
        export_id: String,
        doc_id: String,
        doc_title: String,
        /// pdf | docx | rtf | original
        format: String,
        filename: String,
    },
    TurnEnd {
        /// finished | budget | budget_tokens | turn_cap | failed
        stopped: String,
    },
    Error {
        message: String,
    },
}

/// Project the model-visible conversation from a session log:
/// user and assistant turns in order, proposals as pending
/// facts, and — critically — decided edits as update lines in
/// exactly the wording the Piece 86 thread-context injection
/// used, so a stale "pending" turn can never outrank the log.
/// Tool calls/results are trace, not conversation, and are not
/// projected; neither are turn/step markers.
pub fn derive_context(events: &[SessionEvent]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for ev in events {
        match ev {
            SessionEvent::UserMessage { text } => {
                let text: String = text.chars().take(600).collect();
                lines.push(format!("User: {text}"));
            }
            SessionEvent::AssistantMessage { text } => {
                let text: String = text.chars().take(600).collect();
                lines.push(format!("Assistant: {text}"));
            }
            SessionEvent::ApprovalRequired {
                doc_title,
                instruction,
                ..
            } => {
                lines.push(format!(
                    "[An edit to “{doc_title}” was proposed (“{instruction}”) and is pending the user's approval.]"
                ));
            }
            SessionEvent::ApprovalDecided {
                doc_title,
                decision,
                version,
                ..
            } => {
                if decision == "approved" {
                    lines.push(format!(
                        "[Update: the proposed edit to “{doc_title}” was APPROVED and written back as version {} — the document's current text is the edited text.]",
                        version.unwrap_or(2)
                    ));
                } else {
                    lines.push(format!(
                        "[Update: the proposed edit to “{doc_title}” was REJECTED — nothing was written back.]"
                    ));
                }
            }
            SessionEvent::FileOpRequired {
                kind,
                doc_title,
                ..
            } => {
                if kind == "create" {
                    lines.push(format!(
                        "[A new document titled “{doc_title}” was proposed for creation and is pending the user's approval — it does not exist in the vault yet.]"
                    ));
                } else {
                    lines.push(format!(
                        "[Deletion of the document “{doc_title}” was proposed and is pending the user's approval — the document still exists.]"
                    ));
                }
            }
            SessionEvent::FileOpDecided {
                kind,
                doc_title,
                decision,
                result_doc_id,
                ..
            } => {
                lines.push(file_op_decided_line(kind, doc_title, decision, result_doc_id.as_deref()));
            }
            SessionEvent::Compaction { summary, covered } => {
                lines.push(format!(
                    "[Earlier conversation compacted — {covered} earlier events folded into this summary]\n{summary}"
                ));
            }
            SessionEvent::ApprovalGrant { class } => {
                lines.push(format!(
                    "[Approval policy: the user has granted auto-approval for {class} proposals in this thread — {class} proposals are applied immediately without asking.]"
                ));
            }
            SessionEvent::ApprovalGrantRevoked { class } => {
                lines.push(format!(
                    "[Approval policy: the auto-approval grant for {class} proposals in this thread was REVOKED — {class} proposals ask for approval again.]"
                ));
            }
            SessionEvent::ProposalAutoApplied { kind, doc_title, .. } => {
                lines.push(format!(
                    "[Update: the proposed {kind} for “{doc_title}” was AUTO-APPROVED under this thread's approval grant and applied immediately.]"
                ));
            }
            SessionEvent::DocumentExported { doc_title, format, filename, .. } => {
                lines.push(format!(
                    "[Export: “{doc_title}” was exported as {} ({filename}) — the file was attached under that answer as a download button.]",
                    format.to_uppercase()
                ));
            }
            _ => {}
        }
    }
    lines.join("\n")
}

/// The projection line for one decided file operation (Piece 90)
/// — shared by [`derive_context`] and the Piece 91 compaction
/// summary, so a decided create/delete reads identically wherever
/// it survives.
pub fn file_op_decided_line(kind: &str, doc_title: &str, decision: &str, result_doc_id: Option<&str>) -> String {
    match (kind, decision) {
        ("create", "approved") => format!(
            "[Update: the proposed new document “{doc_title}” was APPROVED and created in the vault{} — it now exists and can be searched and read.]",
            result_doc_id.map(|id| format!(" as document {id}")).unwrap_or_default()
        ),
        ("create", _) => format!(
            "[Update: the proposed new document “{doc_title}” was REJECTED — it was not created.]"
        ),
        ("delete", "approved") => format!(
            "[Update: the document “{doc_title}” was DELETED from the vault on the user's approval — it no longer exists; do not look for it or cite it.]"
        ),
        _ => format!(
            "[Update: the proposed deletion of “{doc_title}” was REJECTED — the document is unchanged.]"
        ),
    }
}

// ---------------------------------------------------------------------------
// Context compaction (Piece 91) — how the harness survives long threads
// ---------------------------------------------------------------------------

/// The projected-context budget, in characters.
/// `LEGAL_RAG_CONTEXT_BUDGET_CHARS` overrides; clamped to a sane
/// range so a typo can't disable compaction or starve the model.
pub fn context_budget_chars() -> usize {
    std::env::var("LEGAL_RAG_CONTEXT_BUDGET_CHARS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|n| n.clamp(2_000, 200_000))
        .unwrap_or(24_000)
}

/// The decided-edit projection line — the same wording
/// `derive_context` uses, factored so the compaction summary
/// preserves decided edits verbatim.
fn approval_decided_line(doc_title: &str, decision: &str, version: Option<u64>) -> String {
    if decision == "approved" {
        format!(
            "[Update: the proposed edit to “{doc_title}” was APPROVED and written back as version {} — the document's current text is the edited text.]",
            version.unwrap_or(2)
        )
    } else {
        format!("[Update: the proposed edit to “{doc_title}” was REJECTED — nothing was written back.]")
    }
}

/// Piece 93 — the approval classes currently granted in a
/// session log (grant events add, revoke events remove, in log
/// order). This is the enforcement source for auto-apply: the
/// propose path reads the thread's grants from its log — the
/// grant is auditable precisely because it is an event.
pub fn approval_grants(events: &[SessionEvent]) -> Vec<String> {
    let mut active: Vec<String> = Vec::new();
    for e in events {
        match e {
            SessionEvent::ApprovalGrant { class } => {
                if !active.contains(class) {
                    active.push(class.clone());
                }
            }
            SessionEvent::ApprovalGrantRevoked { class } => {
                active.retain(|c| c != class);
            }
            _ => {}
        }
    }
    active
}

fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let cut: String = s.chars().take(n).collect();
    format!("{cut}…")
}

/// Deterministic extractive summary of a folded event range —
/// the compaction fallback (and, in this codebase, the only
/// summarizer: `derive_context` is a pure synchronous projection
/// used by both chat paths and the tests, with no LLM seam in the
/// store layer; an extractive summary is reproducible and can be
/// unit-proven to keep the facts that matter). Preserves: the
/// original request, nested earlier summaries, the documents
/// read, EVERY decided approval / file operation verbatim,
/// proposals still pending, and the latest conclusion.
pub fn extractive_summary(events: &[SessionEvent]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut turns = 0usize;
    let mut docs_read: Vec<String> = Vec::new();
    let mut decided: Vec<String> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut exports: Vec<String> = Vec::new();
    let mut last_assistant: Option<String> = None;
    for e in events {
        match e {
            SessionEvent::TurnStart { .. } => turns += 1,
            SessionEvent::UserMessage { text } => {
                if !lines.iter().any(|l: &String| l.starts_with("Original request:")) {
                    lines.push(format!("Original request: {}", truncate_chars(text, 400)));
                }
            }
            SessionEvent::Compaction { summary, .. } => {
                lines.push(format!("Earlier summary: {}", truncate_chars(summary, 600)));
            }
            SessionEvent::ToolCall { tool, args_digest, .. } if tool == "read_document" => {
                if !args_digest.is_empty() && !docs_read.contains(args_digest) {
                    docs_read.push(args_digest.clone());
                }
            }
            SessionEvent::AssistantMessage { text } => {
                last_assistant = Some(text.clone());
            }
            SessionEvent::ApprovalDecided {
                doc_title,
                decision,
                version,
                ..
            } => decided.push(approval_decided_line(doc_title, decision, *version)),
            SessionEvent::FileOpDecided {
                kind,
                doc_title,
                decision,
                result_doc_id,
                ..
            } => decided.push(file_op_decided_line(
                kind,
                doc_title,
                decision,
                result_doc_id.as_deref(),
            )),
            SessionEvent::ApprovalRequired {
                edit_id,
                doc_title,
                ..
            } => {
                let decided_already = events.iter().any(|x| {
                    matches!(x, SessionEvent::ApprovalDecided { edit_id: id, .. } if id == edit_id)
                });
                if !decided_already {
                    pending.push(format!(
                        "an edit of “{doc_title}” (proposal {edit_id}) is still awaiting the user's decision"
                    ));
                }
            }
            SessionEvent::FileOpRequired {
                op_id,
                kind,
                doc_title,
                ..
            } => {
                let decided_already = events.iter().any(|x| {
                    matches!(x, SessionEvent::FileOpDecided { op_id: id, .. } if id == op_id)
                });
                if !decided_already {
                    pending.push(format!(
                        "a {kind} proposal for “{doc_title}” (proposal {op_id}) is still awaiting the user's decision"
                    ));
                }
            }
            SessionEvent::DocumentExported { doc_title, format, filename, .. } => {
                exports.push(format!("“{doc_title}” as {} ({filename})", format.to_uppercase()));
            }
            _ => {}
        }
    }
    lines.push(format!("Turns folded: {turns}"));
    let grants = approval_grants(events);
    if !grants.is_empty() {
        lines.push(format!(
            "Approval grants active in this thread: {} (proposals of these classes auto-apply).",
            grants.join(", ")
        ));
    }
    if !docs_read.is_empty() {
        lines.push(format!(
            "Documents read: {}",
            docs_read.iter().take(10).cloned().collect::<Vec<_>>().join("; ")
        ));
    }
    lines.extend(decided);
    if !exports.is_empty() {
        lines.push(format!(
            "Exports handed over: {}",
            exports.iter().take(10).cloned().collect::<Vec<_>>().join("; ")
        ));
    }
    for p in pending {
        lines.push(format!("[Still pending: {p}.]"));
    }
    if let Some(text) = last_assistant {
        lines.push(format!(
            "Latest conclusion before compaction: {}",
            truncate_chars(&text, 300)
        ));
    }
    lines.join("\n")
}

/// Fold a session log so its projection fits `budget`: returns
/// the replacement log (a leading [`SessionEvent::Compaction`]
/// plus the most recent turns verbatim), or `None` when the log
/// already fits or cannot fold (a single turn is the loop's own
/// budget problem, not compaction's). Split points are turn
/// boundaries; the smallest fold that fits wins, so as much
/// recent context as possible stays verbatim.
pub fn compact_events(events: &[SessionEvent], budget: usize) -> Option<Vec<SessionEvent>> {
    if derive_context(events).chars().count() <= budget {
        return None;
    }
    // Grants active at the fold point are re-emitted as events
    // right after the Compaction event: enforcement reads grants
    // from the log, so a folded grant must survive as an event,
    // not only as summary text (Piece 93).
    let with_grants = |prefix: &[SessionEvent], mut folded: Vec<SessionEvent>| -> Vec<SessionEvent> {
        for (k, class) in approval_grants(prefix).into_iter().enumerate() {
            folded.insert(1 + k, SessionEvent::ApprovalGrant { class });
        }
        folded
    };
    let starts: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, SessionEvent::TurnStart { .. }))
        .map(|(i, _)| i)
        .collect();
    for &i in starts.iter().skip(1) {
        let summary = extractive_summary(&events[..i]);
        let mut folded = vec![SessionEvent::Compaction { summary, covered: i }];
        folded.extend_from_slice(&events[i..]);
        let folded = with_grants(&events[..i], folded);
        if derive_context(&folded).chars().count() <= budget {
            return Some(folded);
        }
    }
    // Even the maximum fold does not fit (the recent turn itself
    // is huge): fold everything before the last turn and cap the
    // summary at half the budget — best effort, honestly bounded.
    let last = *starts.last()?;
    if last == 0 {
        return None;
    }
    let mut summary = extractive_summary(&events[..last]);
    let cap = budget / 2;
    if summary.chars().count() > cap {
        summary = truncate_chars(&summary, cap);
    }
    let mut folded = vec![SessionEvent::Compaction { summary, covered: last }];
    folded.extend_from_slice(&events[last..]);
    Some(with_grants(&events[..last], folded))
}

// ---------------------------------------------------------------------------
// Prompt assembly — named, ordered sections
// ---------------------------------------------------------------------------

/// One named section of the assembled system prompt. Sections
/// carry their own leading separator (the loop's historic
/// format); assembly concatenates the non-empty sections in
/// `order` order.
#[derive(Debug, Clone)]
pub struct PromptSection {
    pub name: &'static str,
    pub order: usize,
    pub body: String,
}

/// Assembles a system prompt from registered sections. A section
/// whose body is empty contributes nothing — this is how a
/// non-admitted plugin's schema stays absent: it is simply never
/// rendered into the tools section.
#[derive(Debug, Default)]
pub struct PromptAssembler {
    sections: Vec<PromptSection>,
}

impl PromptAssembler {
    pub fn new() -> Self {
        Self {
            sections: Vec::new(),
        }
    }

    pub fn add(&mut self, section: PromptSection) -> &mut Self {
        self.sections.push(section);
        self
    }

    /// Section names in assembly order — for tests and debugging.
    pub fn section_names(&self) -> Vec<&'static str> {
        let mut ordered: Vec<&PromptSection> = self.sections.iter().collect();
        ordered.sort_by_key(|s| s.order);
        ordered
            .into_iter()
            .filter(|s| !s.body.is_empty())
            .map(|s| s.name)
            .collect()
    }

    pub fn assemble(&self) -> String {
        let mut ordered: Vec<&PromptSection> = self.sections.iter().collect();
        ordered.sort_by_key(|s| s.order);
        ordered
            .into_iter()
            .filter(|s| !s.body.is_empty())
            .map(|s| s.body.clone())
            .collect::<Vec<_>>()
            .join("")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;

    fn name_set(v: Vec<String>) -> HashSet<String> {
        v.into_iter().collect()
    }

    #[test]
    fn admission_matches_the_historic_tool_sets() {
        let reg = build_registry();
        // Top-level with no seams = the Piece 84 default set,
        // exactly (the historic `all_tool_names()`).
        assert_eq!(
            name_set(reg.admitted_names(RunAudience::TopLevel, &[])),
            name_set(crate::tools::all_tool_names())
        );
        // Top-level with every seam = the full chat registry
        // (team_research is already in chat_tool_names since
        // Piece 88; the assertion keeps the historic shape).
        let mut want = name_set(crate::tools::chat_tool_names());
        want.insert("team_research".to_string());
        assert_eq!(
            name_set(reg.admitted_names(
                RunAudience::TopLevel,
                &["edit", "draft", "analyze", "workflow", "team", "create", "delete", "doc_admin", "export"]
            )),
            want
        );
        // A single seam admits exactly its own plugin.
        let only_edit = reg.admitted_names(RunAudience::TopLevel, &["edit"]);
        assert!(only_edit.contains(&"edit_document".to_string()));
        assert!(!only_edit.contains(&"draft_document".to_string()));
        assert!(!only_edit.contains(&"team_research".to_string()));
        // Piece 90: the file-operation seams admit their own
        // plugins and nothing else's.
        let only_create = reg.admitted_names(RunAudience::TopLevel, &["create"]);
        assert!(only_create.contains(&"create_document".to_string()));
        assert!(!only_create.contains(&"delete_document".to_string()));
        let only_admin = reg.admitted_names(RunAudience::TopLevel, &["doc_admin"]);
        assert!(only_admin.contains(&"rename_document".to_string()));
        assert!(only_admin.contains(&"file_document".to_string()));
        assert!(!only_admin.contains(&"create_document".to_string()));
        // Sub-agents: no spawn, no seam plugins, but the retrieval
        // legs (including deep_research) are available.
        let sub = name_set(reg.admitted_names(RunAudience::SubAgent, &["edit", "draft", "analyze", "workflow", "team", "create", "delete", "doc_admin"]));
        assert!(!sub.contains("spawn_subagent"));
        assert!(!sub.contains("edit_document"));
        assert!(!sub.contains("draft_document"));
        assert!(!sub.contains("analyze_documents"));
        assert!(!sub.contains("run_workflow"));
        assert!(!sub.contains("team_research"));
        assert!(!sub.contains("create_document"));
        assert!(!sub.contains("delete_document"));
        assert!(!sub.contains("rename_document"));
        assert!(!sub.contains("file_document"));
        assert!(!sub.contains("export_document"));
        assert!(sub.contains("vault_search"));
        assert!(sub.contains("deep_research"));
        assert!(reg.subagent_may_use("vault_search"));
        assert!(!reg.subagent_may_use("spawn_subagent"));
        assert!(!reg.subagent_may_use("no_such_tool"));
    }

    #[test]
    fn plugin_manifests_carry_schemas_and_scope_behaviour() {
        let reg = build_registry();
        let deep = reg.get("deep_research").unwrap();
        assert_eq!(deep.scope, ScopeBehavior::RefusesScoped);
        assert!(deep.input_schema.get("properties").is_some());
        let team = reg.get("team_research").expect("team_research plugin registered");
        assert_eq!(team.seam, Some(Seam::Team));
        assert!(!team.in_default_set);
        assert!(!team.subagent_allowed);
        assert!(reg.get("edit_document").is_some());
        assert_eq!(reg.plugins().len(), crate::tools::tool_defs().len());
    }

    struct RejectHook;

    impl PreExecuteHook for RejectHook {
        fn name(&self) -> &'static str {
            "reject_all"
        }
        fn check(&self, _ctx: &ToolCallContext) -> Result<(), String> {
            Err("rejected by the test hook".to_string())
        }
    }

    fn call_ctx(tool: &str) -> ToolCallContext {
        ToolCallContext {
            tool: tool.to_string(),
            args: json!({ "query": "deposit" }),
            scope_docs: None,
            steps_done: 1,
            tokens_so_far: 10,
            max_steps: None,
            max_tokens: None,
        }
    }

    #[test]
    fn a_hook_can_reject_a_call() {
        let pipeline = HookPipeline::new(vec![Arc::new(RejectHook)], vec![]);
        let err = pipeline.pre_execute(&call_ctx("vault_search")).unwrap_err();
        assert_eq!(err, "rejected by the test hook");
        // The standard pipeline passes a well-formed call…
        let standard = default_pipeline();
        assert!(standard.pre_execute(&call_ctx("vault_search")).is_ok());
        // …rejects a schema violation with the validator's message…
        let mut bad = call_ctx("vault_search");
        bad.args = json!({});
        let err = standard.pre_execute(&bad).unwrap_err();
        assert!(err.contains("missing required argument"), "{err}");
        // …and enforces the scope guard for deep_research.
        let mut scoped = call_ctx("deep_research");
        scoped.scope_docs = Some(vec!["doc-a".to_string()]);
        scoped.args = json!({ "question": "q" });
        let err = standard.pre_execute(&scoped).unwrap_err();
        assert!(err.contains("cannot be confined"), "{err}");
    }

    #[test]
    fn a_hook_observes_a_completed_call() {
        let trace = Arc::new(TraceRecordHook::new());
        let records = trace.records.clone();
        let cites = Arc::new(CitationCaptureHook::new());
        let total = cites.total.clone();
        let pipeline = HookPipeline::new(vec![], vec![trace, cites]);
        pipeline.post_execute(&ToolCallRecord {
            tool: "vault_search".to_string(),
            args_digest: "deposit".to_string(),
            status: "ok".to_string(),
            error: None,
            result_chars: 120,
            tokens_estimate: 42,
            duration_ms: 7,
            citations: 3,
        });
        pipeline.post_execute(&ToolCallRecord {
            tool: "read_document".to_string(),
            args_digest: "doc-a".to_string(),
            status: "error".to_string(),
            error: Some("nope".to_string()),
            result_chars: 10,
            tokens_estimate: 0,
            duration_ms: 1,
            citations: 0,
        });
        let seen = records.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].tool, "vault_search");
        assert_eq!(seen[1].status, "error");
        assert_eq!(*total.lock().unwrap(), 3);
    }

    #[test]
    fn budget_guard_allows_the_first_call_and_stops_a_spent_run() {
        let hook = BudgetGuardHook;
        let mut ctx = call_ctx("vault_search");
        ctx.steps_done = 0;
        ctx.max_tokens = Some(1);
        ctx.tokens_so_far = 500;
        assert!(hook.check(&ctx).is_ok(), "a cap is not a veto on the first call");
        ctx.steps_done = 1;
        let err = hook.check(&ctx).unwrap_err();
        assert!(err.contains("token budget"), "{err}");
    }

    #[test]
    fn session_projection_includes_decided_edits_as_updates() {
        let events = vec![
            SessionEvent::UserMessage {
                text: "What is the notice period in the tenancy note?".to_string(),
            },
            SessionEvent::ToolCall {
                n: 1,
                tool: "read_document".to_string(),
                args_digest: "doc-1".to_string(),
            },
            SessionEvent::AssistantMessage {
                text: "It is three months.".to_string(),
            },
            SessionEvent::UserMessage {
                text: "Change it to two months.".to_string(),
            },
            SessionEvent::ApprovalRequired {
                edit_id: "edit-1".to_string(),
                doc_id: "doc-1".to_string(),
                doc_title: "Tenancy note".to_string(),
                instruction: "make it two months".to_string(),
            },
            SessionEvent::AssistantMessage {
                text: "Proposed and awaiting approval.".to_string(),
            },
            SessionEvent::ApprovalDecided {
                edit_id: "edit-1".to_string(),
                doc_title: "Tenancy note".to_string(),
                decision: "approved".to_string(),
                version: Some(3),
            },
        ];
        let ctx = derive_context(&events);
        assert!(ctx.contains("User: What is the notice period"), "{ctx}");
        assert!(ctx.contains("Assistant: It is three months."), "{ctx}");
        assert!(ctx.contains("pending the user's approval"), "{ctx}");
        assert!(
            ctx.contains("[Update: the proposed edit to “Tenancy note” was APPROVED and written back as version 3 — the document's current text is the edited text.]"),
            "{ctx}"
        );
        // Tool calls are trace, not conversation: not projected.
        assert!(!ctx.contains("read_document"), "{ctx}");

        let rejected = vec![SessionEvent::ApprovalDecided {
            edit_id: "e".to_string(),
            doc_title: "Note".to_string(),
            decision: "rejected".to_string(),
            version: None,
        }];
        assert!(derive_context(&rejected).contains("REJECTED — nothing was written back"));
        // The log round-trips through JSON (the thread store's format).
        let bytes = serde_json::to_string(&events).unwrap();
        let back: Vec<SessionEvent> = serde_json::from_str(&bytes).unwrap();
        assert_eq!(back, events);
    }

    #[test]
    fn session_projection_includes_decided_file_operations() {
        let events = vec![
            SessionEvent::FileOpRequired {
                op_id: "op-1".to_string(),
                kind: "create".to_string(),
                doc_id: String::new(),
                doc_title: "Harness check note".to_string(),
                instruction: "create it".to_string(),
            },
            SessionEvent::FileOpDecided {
                op_id: "op-1".to_string(),
                kind: "create".to_string(),
                doc_title: "Harness check note".to_string(),
                decision: "approved".to_string(),
                result_doc_id: Some("doc-new".to_string()),
            },
            SessionEvent::FileOpDecided {
                op_id: "op-2".to_string(),
                kind: "delete".to_string(),
                doc_title: "Old note".to_string(),
                decision: "approved".to_string(),
                result_doc_id: None,
            },
            SessionEvent::FileOpDecided {
                op_id: "op-3".to_string(),
                kind: "delete".to_string(),
                doc_title: "Keep me".to_string(),
                decision: "rejected".to_string(),
                result_doc_id: None,
            },
        ];
        let ctx = derive_context(&events);
        assert!(ctx.contains("proposed for creation and is pending"), "{ctx}");
        assert!(ctx.contains("created in the vault as document doc-new"), "{ctx}");
        assert!(ctx.contains("“Old note” was DELETED from the vault"), "{ctx}");
        assert!(ctx.contains("proposed deletion of “Keep me” was REJECTED"), "{ctx}");
        let bytes = serde_json::to_string(&events).unwrap();
        let back: Vec<SessionEvent> = serde_json::from_str(&bytes).unwrap();
        assert_eq!(back, events);
    }

    #[test]
    fn prompt_assembly_orders_sections_and_skips_empty_ones() {
        let mut asm = PromptAssembler::new();
        asm.add(PromptSection {
            name: "standing",
            order: 40,
            body: "\n\nSTANDING".to_string(),
        });
        asm.add(PromptSection {
            name: "base",
            order: 0,
            body: "BASE".to_string(),
        });
        asm.add(PromptSection {
            name: "plan",
            order: 30,
            body: String::new(),
        });
        asm.add(PromptSection {
            name: "tools",
            order: 10,
            body: "\n\nTOOLS".to_string(),
        });
        assert_eq!(asm.section_names(), vec!["base", "tools", "standing"]);
        assert_eq!(asm.assemble(), "BASE\n\nTOOLS\n\nSTANDING");
    }

    fn fat_turn(n: usize, filler: &str) -> Vec<SessionEvent> {
        vec![
            SessionEvent::TurnStart { goal: format!("question {n}") },
            SessionEvent::UserMessage { text: format!("question {n}") },
            SessionEvent::AssistantMessage { text: filler.repeat(60) },
            SessionEvent::TurnEnd { stopped: "finished".to_string() },
        ]
    }

    #[test]
    fn compaction_is_none_when_within_budget() {
        let events = fat_turn(1, "short ");
        assert!(compact_events(&events, 24_000).is_none());
        assert!(compact_events(&[], 24_000).is_none());
    }

    #[test]
    fn compaction_folds_old_turns_keeps_recent_verbatim_and_decided_ops() {
        // Six fat turns; turn 1 carries a decided create + a
        // decided edit that must survive compaction verbatim.
        let mut events: Vec<SessionEvent> = Vec::new();
        events.extend(fat_turn(1, "alpha filler text "));
        events.push(SessionEvent::FileOpDecided {
            op_id: "op-1".to_string(),
            kind: "create".to_string(),
            doc_title: "Escrow note".to_string(),
            decision: "approved".to_string(),
            result_doc_id: Some("doc-created-1".to_string()),
        });
        events.push(SessionEvent::ApprovalDecided {
            edit_id: "e-1".to_string(),
            doc_title: "Lease".to_string(),
            decision: "approved".to_string(),
            version: Some(2),
        });
        for n in 2..=6 {
            events.extend(fat_turn(n, "beta filler text "));
        }
        let full = derive_context(&events);
        assert!(full.chars().count() > 4_000, "fixture must exceed the test budget: {}", full.chars().count());

        let folded = compact_events(&events, 4_000).expect("over-budget log must fold");
        let ctx = derive_context(&folded);
        assert!(ctx.chars().count() <= 4_000, "projection respects the budget: {}", ctx.chars().count());
        assert!(matches!(folded[0], SessionEvent::Compaction { .. }), "folded log leads with a Compaction event");
        // Decided operations from the folded range survive.
        assert!(ctx.contains("doc-created-1"), "decided create survives compaction: {ctx}");
        assert!(ctx.contains("written back as version 2"), "decided edit survives compaction: {ctx}");
        // The most recent turn stays verbatim.
        assert!(ctx.contains("question 6"), "recent turn kept verbatim: {ctx}");
        // Compacting the folded log again (still within budget)
        // is a no-op — no compaction-upon-compaction churn.
        assert!(compact_events(&folded, 4_000).is_none());
    }

    #[test]
    fn compaction_keeps_pending_proposals_visible() {
        let mut events: Vec<SessionEvent> = Vec::new();
        events.push(SessionEvent::TurnStart { goal: "edit the lease".to_string() });
        events.push(SessionEvent::UserMessage { text: "edit the lease".to_string() });
        events.push(SessionEvent::ApprovalRequired {
            edit_id: "e-pending".to_string(),
            doc_id: "doc-1".to_string(),
            doc_title: "Lease".to_string(),
            instruction: "notice to two months".to_string(),
        });
        for n in 2..=6 {
            events.extend(fat_turn(n, "gamma filler text "));
        }
        let folded = compact_events(&events, 3_000).expect("must fold");
        let ctx = derive_context(&folded);
        assert!(ctx.contains("Still pending"), "pending proposal survives compaction: {ctx}");
        assert!(ctx.contains("e-pending"), "pending proposal id survives: {ctx}");
    }

    #[test]
    fn mcp_subset_is_read_only_and_complete() {
        let reg = build_registry();
        let names: Vec<&str> = reg.mcp_manifests().iter().map(|p| p.id).collect();
        assert_eq!(names.len(), MCP_PLUGINS.len());
        for expected in ["vault_search", "read_document", "list_workspace", "graph_query", "web_research"] {
            assert!(reg.mcp_admits(expected), "{expected} must be MCP-admitted");
        }
        for forbidden in [
            "edit_document", "create_document", "delete_document", "rename_document",
            "file_document", "draft_document", "run_workflow", "team_research",
            "analyze_documents", "deep_research", "spawn_subagent", "export_document",
        ] {
            assert!(!reg.mcp_admits(forbidden), "{forbidden} must NOT be MCP-admitted");
        }
        for p in reg.mcp_manifests() {
            assert!(p.in_default_set && p.seam.is_none(), "MCP plugin {} must be default-set + seam-free", p.id);
        }
    }

    #[test]
    fn profiles_only_narrow_admission() {
        // A top-level run carrying every seam: the widest set.
        let reg = build_registry();
        let all_seams = ["edit", "draft", "analyze", "workflow", "team", "create", "delete", "doc_admin", "export"];
        let full = reg.admitted_names(RunAudience::TopLevel, &all_seams);
        // Full is the identity filter.
        assert_eq!(profile_admitted(PROFILE_FULL, &full), full);
        // Research: every write plugin is gone, research tools stay.
        let research = profile_admitted(PROFILE_RESEARCH, &full);
        for gone in ["edit_document", "create_document", "delete_document", "rename_document", "file_document", "draft_document", "run_workflow", "analyze_documents"] {
            assert!(!research.iter().any(|n| n == gone), "research profile must exclude {gone}");
        }
        // export_document is read-class (Piece 94): it survives
        // the research profile like the other read tools.
        for kept in ["vault_search", "read_document", "web_research", "deep_research", "graph_query", "team_research", "export_document"] {
            assert!(research.iter().any(|n| n == kept), "research profile must keep {kept}");
        }
        // Drafting & files: draft + file ops stay; team/workflow/research-only go.
        let drafting = profile_admitted(PROFILE_DRAFTING, &full);
        for kept in ["draft_document", "edit_document", "create_document", "delete_document", "rename_document", "file_document", "read_document"] {
            assert!(drafting.iter().any(|n| n == kept), "drafting profile must keep {kept}");
        }
        for gone in ["team_research", "run_workflow", "analyze_documents", "deep_research", "spawn_subagent", "web_research", "graph_query"] {
            assert!(!drafting.iter().any(|n| n == gone), "drafting profile must exclude {gone}");
        }
        // A profile never widens: filtering a sub-agent's set can
        // never produce a seam plugin.
        let sub = reg.admitted_names(RunAudience::SubAgent, &all_seams);
        for profile in [PROFILE_FULL, PROFILE_RESEARCH, PROFILE_DRAFTING] {
            let narrowed = profile_admitted(profile, &sub);
            assert!(narrowed.iter().all(|n| sub.contains(n)), "profile {profile} widened the sub-agent set");
            assert!(narrowed.iter().all(|n| reg.subagent_may_use(n)), "profile {profile} granted a seam plugin to a sub-agent");
        }
        // Unknown keys normalize to full.
        assert_eq!(normalize_profile(Some("nonsense")), PROFILE_FULL);
        assert_eq!(normalize_profile(None), PROFILE_FULL);
        assert_eq!(normalize_profile(Some("Research")), PROFILE_RESEARCH);
    }

    #[test]
    fn approval_grants_track_grant_and_revoke() {
        let mut events = vec![
            SessionEvent::ApprovalGrant { class: "edit".to_string() },
            SessionEvent::ApprovalGrant { class: "create".to_string() },
            SessionEvent::ApprovalGrant { class: "edit".to_string() },
        ];
        assert_eq!(approval_grants(&events), vec!["edit".to_string(), "create".to_string()]);
        events.push(SessionEvent::ApprovalGrantRevoked { class: "edit".to_string() });
        assert_eq!(approval_grants(&events), vec!["create".to_string()]);
        let ctx = derive_context(&events);
        assert!(ctx.contains("auto-approval for edit proposals"), "{ctx}");
        assert!(ctx.contains("REVOKED"), "{ctx}");
        // A grant survives compaction as an EVENT (enforcement
        // reads the log), not just as summary text.
        let mut long: Vec<SessionEvent> = vec![SessionEvent::ApprovalGrant { class: "edit".to_string() }];
        for n in 1..=6 {
            long.extend(fat_turn(n, "delta filler text "));
        }
        let folded = compact_events(&long, 3_000).expect("must fold");
        assert_eq!(approval_grants(&folded), vec!["edit".to_string()]);
        assert!(derive_context(&folded).contains("Approval grants active"), "summary names the grant");
    }

    #[test]
    fn attempt_events_are_recorded_but_excluded_from_the_projection() {
        let events = vec![
            SessionEvent::UserMessage { text: "find the deposit clause".to_string() },
            SessionEvent::Attempt {
                tool: "vault_search".to_string(),
                message: "SECRET_ATTEMPT_MARKER upstream timeout".to_string(),
            },
            SessionEvent::AssistantMessage { text: "Found it.".to_string() },
        ];
        let ctx = derive_context(&events);
        assert!(ctx.contains("find the deposit clause"));
        assert!(ctx.contains("Found it."));
        assert!(!ctx.contains("SECRET_ATTEMPT_MARKER"), "attempts must not pollute model context: {ctx}");
        // …but the event itself is durable in the log.
        assert_eq!(events.len(), 3);
    }
}
