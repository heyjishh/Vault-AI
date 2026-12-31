//! One-box Agent Chat (Piece 86).
//!
//! ONE textbox: the user types a message and the model itself
//! decides what to do with it — answer from the vault, research the
//! web, query the graph, delegate to sub-agents, or propose a
//! document edit. There is no mode or workflow parameter; the
//! front door is the Piece 84 tool loop with the full registry,
//! driven by [`ToolAgent::run_hooked`] with two hooks:
//!
//! - a live event sink, projected onto SSE events (status,
//!   tool_call, tool_result, subagent, approval_required, sources,
//!   delta, done, error) in the same envelope conventions as the
//!   Ask/Interact streams;
//! - an [`EditProposer`] seam whose implementation is the Piece 85
//!   propose core itself ([`doc_edits::create_edit_proposal`]). The
//!   loop can only PROPOSE: an edit becomes an `approval_required`
//!   event, the run's turn completes with the proposal pending, and
//!   approval/rejection happens through the Piece 85 decide
//!   endpoints — after which the thread links the outcome by edit
//!   id when it reloads. The loop never writes a document.
//!
//! Guardrails are inherited, not re-invented: Piece 80 budgets,
//! quota + settle billing as agent runs, run-history records with
//! the full trace, Workspace confinement in the tools (the chat
//! adds no bypass — referenced documents are confined to the
//! thread's scope), and the Confidential Vault is untouched (chat
//! proposes edits to shared documents only; private edit proposals
//! still start from the Piece 85 flow, where the unlock gate lives).
//!
//! Piece 88: chat runs execute through the harness (plugin
//! admission + hook pipeline in `legal_rag_rag::harness`), gain a
//! `team_research` seam (the orchestrated research team behind
//! [`ChatTeamResearcher`]), and every turn appends to the thread's
//! session event log — the follow-up context is projected from
//! that log via `derive_context`, with edit decisions synced in
//! as `ApprovalDecided` events when a later turn is prepared.
//!
//! Piece 94: chat runs also carry the [`DocumentExporter`] seam
//! ([`ChatDocumentExporter`]): when the user asks for a PDF /
//! Word / RTF / original file of a vault document, the loop's
//! `export_document` call records the hand-over in the export
//! store, the turn's message carries the export ids, and the
//! chat renders a download button under the answer (the bytes
//! are rendered at click time by the export download endpoint).

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::Json;
use legal_rag_auth::AuthUser;
use serde::{Deserialize, Serialize};

use crate::agent_chat::{ChatMessage, ChatThread};
use crate::error::ApiError;
use crate::state::AppState;

fn bad_request(msg: String) -> ApiError {
    legal_rag_common::Error::BadRequest(msg).into()
}

fn default_approval_kind() -> String {
    "edit".to_string()
}

fn not_found(msg: &str) -> ApiError {
    legal_rag_common::Error::NotFound(msg.to_string()).into()
}

// ---------------------------------------------------------------------------
// The edit seam: Piece 85's propose core behind the loop's trait.
// ---------------------------------------------------------------------------

struct ChatEditProposer {
    state: AppState,
    user: legal_rag_auth::User,
    /// Piece 93 — the thread this run belongs to (approval
    /// grants are read from its session log).
    thread_id: Option<String>,
}

/// Piece 93 — thread-grant enforcement, shared by all three
/// proposal seams. When the thread's session log carries an
/// approval grant for the proposal's class, the proposal is
/// applied IMMEDIATELY through the normal decide path
/// (`approve_proposal` — guards included) and the write's
/// receipt is returned; the card then renders as applied.
/// A proposal the store deduped onto an already-approved record
/// reports that record's receipt the same way. Any failure
/// leaves the proposal pending for a normal decision — the
/// grant never swallows an error silently into a write.
async fn maybe_auto_apply(
    state: &AppState,
    user: &legal_rag_auth::User,
    thread_id: Option<&str>,
    rec: &crate::edits::EditRecord,
) -> Option<String> {
    if rec.status == "approved" {
        return rec.receipt.clone();
    }
    if rec.status != "pending" {
        return None;
    }
    let tid = thread_id?;
    let thread = state.agent_chats.get(&user.email, tid)?;
    if !legal_rag_rag::approval_grants(&thread.events).contains(&rec.kind) {
        return None;
    }
    match crate::routes::doc_edits::approve_proposal(state, user, &rec.id).await {
        Ok(done) => done.receipt,
        Err(e) => {
            tracing::warn!(
                proposal = %rec.id,
                error = %e.0,
                "auto-apply under a thread grant failed; the proposal stays pending"
            );
            None
        }
    }
}

#[async_trait]
impl legal_rag_rag::EditProposer for ChatEditProposer {
    async fn propose_edit(
        &self,
        doc_id: &str,
        instruction: &str,
    ) -> Result<legal_rag_rag::EditProposalInfo, String> {
        if instruction.trim().is_empty() {
            return Err("the edit instruction is empty".to_string());
        }
        let rec = crate::routes::doc_edits::create_edit_proposal(
            &self.state,
            &self.user,
            doc_id,
            instruction,
            false,
        )
        .await
        .map_err(|e| e.0.to_string())?;
        let auto_applied =
            maybe_auto_apply(&self.state, &self.user, self.thread_id.as_deref(), &rec).await;
        Ok(legal_rag_rag::EditProposalInfo {
            edit_id: rec.id,
            doc_id: rec.doc_id,
            doc_title: rec.doc_title,
            instruction: rec.instruction,
            diff: rec.diff,
            kind: "edit".to_string(),
            chunk_count: 0,
            content_preview: String::new(),
            auto_applied,
        })
    }
}

// ---------------------------------------------------------------------------
// Piece 90 — the file-operation seams: create/delete proposers
// (the Piece 90 cores in doc_edits) and the direct doc-admin seam
// (rename + filing). All mirror the edit seam's shape: the loop
// proposes or names; the server validates and executes.
// ---------------------------------------------------------------------------

struct ChatCreateProposer {
    state: AppState,
    user: legal_rag_auth::User,
    /// The turn's Workspace: a scoped run's created document is
    /// filed there on approval (carried on the proposal record).
    matter_id: Option<String>,
    /// Piece 93 — the run's thread (approval grants).
    thread_id: Option<String>,
}

#[async_trait]
impl legal_rag_rag::CreateProposer for ChatCreateProposer {
    async fn propose_create(
        &self,
        title: &str,
        content: &str,
        format: Option<&str>,
    ) -> Result<legal_rag_rag::EditProposalInfo, String> {
        let rec = crate::routes::doc_edits::create_create_proposal(
            &self.state,
            &self.user,
            title,
            content,
            format,
            self.matter_id.as_deref(),
        )
        .await
        .map_err(|e| e.0.to_string())?;
        let auto_applied =
            maybe_auto_apply(&self.state, &self.user, self.thread_id.as_deref(), &rec).await;
        Ok(legal_rag_rag::EditProposalInfo {
            edit_id: rec.id,
            doc_id: rec.doc_id,
            doc_title: rec.doc_title,
            instruction: rec.instruction,
            diff: rec.diff,
            kind: "create".to_string(),
            chunk_count: 0,
            content_preview: content.chars().take(2000).collect(),
            auto_applied,
        })
    }
}

struct ChatDeleteProposer {
    state: AppState,
    user: legal_rag_auth::User,
    /// Piece 93 — the run's thread (approval grants).
    thread_id: Option<String>,
}

#[async_trait]
impl legal_rag_rag::DeleteProposer for ChatDeleteProposer {
    async fn propose_delete(
        &self,
        doc_id: &str,
    ) -> Result<legal_rag_rag::EditProposalInfo, String> {
        let rec = crate::routes::doc_edits::create_delete_proposal(&self.state, &self.user, doc_id)
            .await
            .map_err(|e| e.0.to_string())?;
        let auto_applied =
            maybe_auto_apply(&self.state, &self.user, self.thread_id.as_deref(), &rec).await;
        Ok(legal_rag_rag::EditProposalInfo {
            edit_id: rec.id,
            doc_id: rec.doc_id,
            doc_title: rec.doc_title,
            instruction: rec.instruction,
            diff: rec.diff,
            kind: "delete".to_string(),
            chunk_count: rec.chunk_count,
            content_preview: String::new(),
            auto_applied,
        })
    }
}

/// Piece 90 — the direct doc-admin seam: rename + filing. Both
/// operations are owner/editor-gated and Workspace-scope-checked
/// server-side (the loop's own scope checks are a second line).
struct ChatDocAdmin {
    state: AppState,
    user: legal_rag_auth::User,
    /// The turn's Workspace (a scoped run may only file into it).
    matter_id: Option<String>,
}

impl ChatDocAdmin {
    fn guard_doc(&self, doc_id: &str) -> Result<legal_rag_rag::DocumentInfo, String> {
        let is_private = self
            .state
            .private_vault
            .list_docs(&self.user.id)
            .map(|docs| docs.iter().any(|d| d.id == doc_id))
            .unwrap_or(false);
        if is_private {
            return Err(
                "Confidential Vault documents are not administered by the agent — manage them from the Private Vault page"
                    .to_string(),
            );
        }
        let info = self
            .state
            .rag
            .doc_info(doc_id)
            .ok_or_else(|| "document not found".to_string())?;
        if !crate::routes::doc_edits::can_edit_shared(&self.state, &self.user, doc_id) {
            return Err("you do not have edit access to this document".to_string());
        }
        Ok(info)
    }
}

#[async_trait]
impl legal_rag_rag::DocAdmin for ChatDocAdmin {
    async fn rename_document(
        &self,
        doc_id: &str,
        new_title: &str,
        scope_docs: &Option<Vec<String>>,
    ) -> Result<String, String> {
        let new_title = new_title.trim();
        if new_title.is_empty() {
            return Err("the new title is empty".to_string());
        }
        if new_title.chars().count() > 300 {
            return Err("the new title is too long (limit 300 chars)".to_string());
        }
        if let Some(scope) = scope_docs {
            if !scope.iter().any(|d| d == doc_id) {
                return Err(format!(
                    "document {doc_id} is outside this run's Workspace — documents can only be renamed inside the run's scope"
                ));
            }
        }
        let info = self.guard_doc(doc_id)?;
        let old = info.title.clone();
        if !self.state.rag.rename_document(doc_id, new_title) {
            return Err("document not found".to_string());
        }
        Ok(format!("Renamed “{old}” to “{new_title}”. The document's content and citations are unchanged."))
    }

    async fn file_document(
        &self,
        doc_id: &str,
        workspace: &str,
        move_doc: bool,
        scope_docs: &Option<Vec<String>>,
    ) -> Result<String, String> {
        if let Some(scope) = scope_docs {
            if !scope.iter().any(|d| d == doc_id) {
                return Err(format!(
                    "document {doc_id} is outside this run's Workspace — only documents inside the run's scope can be filed from here"
                ));
            }
        }
        let info = self.guard_doc(doc_id)?;
        // Resolve the target Workspace by id or exact title, among
        // the Workspaces this user may edit.
        let needle = workspace.trim();
        let matters = self.state.matters.list();
        let target = matters.iter().find(|m| {
            (m.id == needle || m.title.eq_ignore_ascii_case(needle))
                && crate::routes::matters::require_filing_change(&self.state, &self.user, m, Some(doc_id)).is_ok()
        });
        let Some(target) = target else {
            let available: Vec<String> = matters
                .iter()
                .filter(|m| crate::routes::matters::require_filing_change(&self.state, &self.user, m, Some(doc_id)).is_ok())
                .map(|m| m.title.clone())
                .collect();
            return Err(format!(
                "no editable Workspace matches “{needle}” — available Workspaces: {}",
                available.join(", ")
            ));
        };
        // A scoped run files ONLY into its own Workspace: letting
        // it file elsewhere would move data across the boundary.
        if scope_docs.is_some() {
            if self.matter_id.as_deref() != Some(target.id.as_str()) {
                return Err(
                    "a Workspace-scoped run can only file documents into its own Workspace — filing elsewhere would cross the scope boundary"
                        .to_string(),
                );
            }
        }
        // Filing into a Space workspace grants its members the
        // document: owner/admin only, never a viewer/editor
        // re-sharing someone else's document (audit C3).
        if target.space_id.is_some()
            && !crate::routes::matters::doc_owner_or_admin(&self.state, &self.user, doc_id)
        {
            return Err(
                "only the document owner can file it into a Space Workspace".to_string(),
            );
        }
        let mut moved_from = 0usize;
        if move_doc {
            for m in self.state.matters.matters_of_document(doc_id) {
                // Never remove a filing the caller may not change
                // (spaceless: creator/admin, or own doc in default).
                if m.id != target.id
                    && crate::routes::matters::require_filing_change(&self.state, &self.user, &m, Some(doc_id)).is_ok()
                {
                    self.state.matters.remove_document(&m.id, doc_id)?;
                    moved_from += 1;
                }
            }
        }
        self.state.matters.add_document(&target.id, doc_id)?;
        Ok(format!(
            "Filed “{}” into the Workspace “{}”.{}",
            info.title,
            target.title,
            if moved_from > 0 {
                format!(" Moved: removed from {moved_from} other Workspace(s).")
            } else {
                String::new()
            }
        ))
    }
}

// ---------------------------------------------------------------------------
// The export seam (Piece 94): the loop names a document + format;
// the server validates and records the hand-over in the export
// store. Read-class — no approval, nothing is written. The bytes
// are rendered/served later by the download endpoint, from the
// document's current state.
// ---------------------------------------------------------------------------

struct ChatDocumentExporter {
    state: AppState,
    user: legal_rag_auth::User,
}

#[async_trait]
impl legal_rag_rag::DocumentExporter for ChatDocumentExporter {
    async fn export_document(
        &self,
        doc_id: &str,
        format: &str,
    ) -> Result<legal_rag_rag::ExportInfo, String> {
        // Shared vault only: Confidential Vault documents are
        // refused outright, consistent with every other agent seam.
        let is_private = self
            .state
            .private_vault
            .list_docs(&self.user.id)
            .map(|docs| docs.iter().any(|d| d.id == doc_id))
            .unwrap_or(false);
        if is_private {
            return Err(
                "Confidential Vault documents cannot be exported by the agent — download them from the Private Vault page"
                    .to_string(),
            );
        }
        let info = self
            .state
            .rag
            .doc_info(doc_id)
            .ok_or_else(|| "document not found".to_string())?;
        if !crate::routes::matters::doc_visible(&self.state, &self.user, doc_id) {
            return Err("document not found".to_string());
        }
        // An "original" export needs the retained file to exist:
        // refuse here, with the established not-retained message,
        // rather than record a download that would fail at click.
        let original_name = if format == "original" {
            match crate::originals::resolve_original(doc_id) {
                Some((_, name, _)) => Some(name),
                None => {
                    return Err("original file not retained for this document".to_string());
                }
            }
        } else {
            None
        };
        let filename = crate::routes::exports::export_filename(
            &info.title,
            format,
            original_name.as_deref(),
        );
        let record =
            self.state.exports.record(&self.user.email, doc_id, &info.title, format, &filename);
        Ok(legal_rag_rag::ExportInfo {
            id: record.id,
            doc_id: record.doc_id,
            doc_title: record.doc_title,
            format: record.format,
            filename: record.filename,
        })
    }
}

// ---------------------------------------------------------------------------
// The draft seam (Piece 87): the Draft route's core behind the
// loop's DraftGenerator trait — the same extraction pattern as the
// edit seam above. Grounding is confined to the turn's Workspace
// (the core resolves its document scope), and the generation runs
// inside the chat turn's usage scope, so drafts bill with the run.
// ---------------------------------------------------------------------------

struct ChatDraftGenerator {
    state: AppState,
    user: legal_rag_auth::User,
    matter_id: Option<String>,
    terms: Vec<String>,
}

#[async_trait]
impl legal_rag_rag::DraftGenerator for ChatDraftGenerator {
    async fn generate_draft(
        &self,
        kind: &str,
        instructions: &str,
    ) -> Result<legal_rag_rag::DraftInfo, String> {
        if instructions.trim().is_empty() {
            return Err("the draft instructions are empty".to_string());
        }
        let (text, citations) = crate::routes::create::generate_draft(
            &self.state,
            &self.user,
            kind,
            instructions,
            self.matter_id.as_deref(),
            &self.terms,
            // The agent path keeps its Piece 87 semantics: corpus
            // grounding on, Workspace vault mode off, and the
            // Confidential Vault NEVER exposed to the agent.
            true,
            false,
            false,
            legal_rag_rag::CitatorContext::default(),
        )
        .await
        .map_err(|e| e.0.to_string())?;
        Ok(legal_rag_rag::DraftInfo {
            kind: kind.to_string(),
            kind_label: crate::routes::create::draft_kind_label(kind),
            text,
            citations,
        })
    }
}

/// Piece 87 — the `analyze_documents` seam for chat runs: calls
/// the Interact core (shared-vault source only) with the run's
/// Workspace scope enforced server-side.
struct ChatAnalyzer {
    state: AppState,
    user: legal_rag_auth::User,
    terms: Vec<String>,
}

#[async_trait]
impl legal_rag_rag::DocumentAnalyzer for ChatAnalyzer {
    async fn analyze_documents(
        &self,
        action: &str,
        question: Option<&str>,
        document_ids: &[String],
        scope_docs: &Option<Vec<String>>,
    ) -> Result<legal_rag_rag::AnalysisInfo, String> {
        let (text, citations) = crate::routes::create::run_interact_analysis(
            &self.state,
            &self.user,
            action,
            question,
            document_ids,
            scope_docs,
            &self.terms,
        )
        .await
        .map_err(|e| e.0.to_string())?;
        Ok(legal_rag_rag::AnalysisInfo { text, citations })
    }
}

/// Piece 88 — the `team_research` seam for chat runs: the
/// orchestrated research team (lead → specialists → drafter →
/// checker) behind AppState, with the same admin-configured
/// per-run cap the autonomous route applies. The run's Workspace
/// scope is passed through unchanged.
struct ChatTeamResearcher {
    state: AppState,
    terms: Vec<String>,
}

#[async_trait]
impl legal_rag_rag::TeamResearcher for ChatTeamResearcher {
    async fn run_team(
        &self,
        goal: &str,
        scope_docs: &Option<Vec<String>>,
    ) -> Result<legal_rag_rag::TeamRunInfo, String> {
        if goal.trim().is_empty() {
            return Err("the research goal is empty".to_string());
        }
        let mut cfg = legal_rag_rag::OrchestratorConfig::default();
        if let Some(cap) = self.state.settings.get().orchestration_run_cap_tokens {
            cfg.per_run_token_cap = cap.clamp(10_000, 1_000_000);
        }
        let run = self
            .state
            .orchestrator
            .run(
                goal,
                scope_docs.clone(),
                cfg,
                legal_rag_rag::CitatorContext::default(),
                &self.terms,
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(legal_rag_rag::TeamRunInfo {
            report: run.final_report.clone(),
            citations: run.citations.clone(),
            tokens_estimate: run.total_tokens,
            stopped: run.stopped.clone(),
            members: run
                .sub_agents
                .iter()
                .map(|r| format!("{} · {} · {}", r.role, r.name, r.status))
                .collect(),
        })
    }
}

/// Piece 87 — the `run_workflow` seam for chat runs: the fixed
/// workflow engine behind AppState, with the turn's refine terms
/// pooled into every step's retrieval like the Agents page does.
struct ChatWorkflowRunner {
    state: AppState,
    terms: Vec<String>,
    scope_docs: Option<Vec<String>>,
}

#[async_trait]
impl legal_rag_rag::WorkflowRunner for ChatWorkflowRunner {
    async fn run_workflow(
        &self,
        workflow: &str,
        input: &str,
    ) -> Result<legal_rag_rag::WorkflowInfo, String> {
        if input.trim().is_empty() {
            return Err("the workflow input is empty".to_string());
        }
        let run = self
            .state
            .workflows
            .run_budgeted(workflow, input, &self.terms, None, self.scope_docs.clone())
            .await
            .map_err(|e| e.to_string())?;
        Ok(legal_rag_rag::WorkflowInfo {
            name: run.workflow_name.clone(),
            report: run.final_report.clone(),
            citations: run.citations.clone(),
            tokens_estimate: run.tokens_estimate,
            stopped: run.stopped.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// SSE events
// ---------------------------------------------------------------------------

/// One event on the chat stream, serialized like `QueryEvent`
/// (`{"type": ...}`) and named on the SSE envelope.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentChatEvent {
    Status {
        message: String,
    },
    ToolCall {
        n: usize,
        tool: String,
        args_digest: String,
    },
    ToolResult {
        n: usize,
        tool: String,
        status: String,
        summary: String,
        result_chars: usize,
        tokens_estimate: u64,
        duration_ms: u64,
    },
    /// A sub-agent spawn (phase "spawned") or its completion
    /// (phase "completed", with the child's stop reason and spend).
    SubAgent {
        phase: String,
        n: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stopped: Option<String>,
        #[serde(default)]
        steps: usize,
        #[serde(default)]
        tokens_estimate: u64,
    },
    /// A document edit was proposed and is pending the user's
    /// decision (Piece 85 decide endpoints). Carries the full diff
    /// so the approval card renders without another fetch.
    /// Piece 90: also carries create/delete proposals — `kind`
    /// says which, a delete carries its `chunk_count`, a create
    /// carries a `content_preview`.
    ApprovalRequired {
        edit_id: String,
        doc_id: String,
        doc_title: String,
        instruction: String,
        diff: legal_rag_rag::PassageDiff,
        #[serde(default = "default_approval_kind")]
        kind: String,
        #[serde(default)]
        chunk_count: usize,
        #[serde(default)]
        content_preview: String,
        /// Piece 93 — when the proposal was auto-approved under
        /// a per-thread approval grant, the write's receipt; the
        /// card renders as already applied, not pending.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auto_applied: Option<String>,
    },
    /// A document export was created (Piece 94) — the chat
    /// renders it as a download button under the answer.
    ExportCreated {
        export: legal_rag_rag::ExportInfo,
    },
    Sources {
        citations: Vec<legal_rag_rag::Citation>,
    },
    /// Piece 98 — one thinking trace from the run (Thinking
    /// toggle on). The client renders it in a collapsible
    /// "Thinking" section above the answer.
    Thinking {
        text: String,
    },
    Delta {
        text: String,
    },
    Done {
        thread_id: String,
        run_id: String,
        tokens: u64,
        stopped: String,
        edit_ids: Vec<String>,
        /// Piece 94 — the turn's exports, so a client that missed
        /// the live `export_created` events still renders every
        /// download button.
        exports: Vec<legal_rag_rag::ExportInfo>,
    },
    /// A failed turn: labelled, and the thread still holds what
    /// happened — never a bare stream close.
    Error {
        message: String,
        partial: bool,
    },
}

impl AgentChatEvent {
    /// (SSE event name, JSON data) — the Ask stream's envelope.
    fn to_sse(&self) -> (String, String) {
        let name = match self {
            AgentChatEvent::Status { .. } => "status",
            AgentChatEvent::ToolCall { .. } => "tool_call",
            AgentChatEvent::ToolResult { .. } => "tool_result",
            AgentChatEvent::SubAgent { .. } => "subagent",
            AgentChatEvent::ApprovalRequired { .. } => "approval_required",
            AgentChatEvent::ExportCreated { .. } => "export_created",
            AgentChatEvent::Sources { .. } => "sources",
            AgentChatEvent::Thinking { .. } => "thinking",
            AgentChatEvent::Delta { .. } => "delta",
            AgentChatEvent::Done { .. } => "done",
            AgentChatEvent::Error { .. } => "error",
        };
        (name.to_string(), serde_json::to_string(self).unwrap_or_default())
    }
}

/// Project one loop event onto the chat stream. A sub-agent spawn
/// becomes a `subagent` event INSTEAD of a tool_call/tool_result
/// pair (the frontend renders it as its own card); everything else
/// maps one-to-one.
fn map_loop_event(ev: legal_rag_rag::ToolLoopEvent) -> Option<AgentChatEvent> {
    use legal_rag_rag::ToolLoopEvent as E;
    Some(match ev {
        E::Status { message } => AgentChatEvent::Status { message },
        E::ToolCall { n, tool, args_digest } => {
            if tool == "spawn_subagent" {
                AgentChatEvent::SubAgent {
                    phase: "spawned".to_string(),
                    n,
                    goal: Some(args_digest),
                    stopped: None,
                    steps: 0,
                    tokens_estimate: 0,
                }
            } else {
                AgentChatEvent::ToolCall { n, tool, args_digest }
            }
        }
        E::ToolResult { n, tool, status, summary, result_chars, tokens_estimate, duration_ms, child } => {
            if tool == "spawn_subagent" {
                AgentChatEvent::SubAgent {
                    phase: "completed".to_string(),
                    n,
                    goal: child.as_ref().map(|c| c.goal.clone()),
                    stopped: child.as_ref().map(|c| c.stopped.clone()),
                    steps: child.map(|c| c.steps).unwrap_or(0),
                    tokens_estimate,
                }
            } else {
                AgentChatEvent::ToolResult {
                    n,
                    tool,
                    status,
                    summary,
                    result_chars,
                    tokens_estimate,
                    duration_ms,
                }
            }
        }
        E::EditProposed { proposal } => AgentChatEvent::ApprovalRequired {
            edit_id: proposal.edit_id,
            doc_id: proposal.doc_id,
            doc_title: proposal.doc_title,
            instruction: proposal.instruction,
            diff: proposal.diff,
            kind: proposal.kind,
            chunk_count: proposal.chunk_count,
            content_preview: proposal.content_preview,
            auto_applied: proposal.auto_applied,
        },
        E::ExportCreated { export } => AgentChatEvent::ExportCreated { export },
        E::Sources { citations } => AgentChatEvent::Sources { citations },
        E::Thinking { text } => AgentChatEvent::Thinking { text },
        E::Delta { text } => AgentChatEvent::Delta { text },
    })
}

// ---------------------------------------------------------------------------
// One chat turn
// ---------------------------------------------------------------------------

/// Deserialize a list field that may arrive as explicit `null` as an
/// empty list. `#[serde(default)]` alone only covers an *absent*
/// field; a present `null` still fails with "invalid type: null,
/// expected a sequence". The composer sends `matter_ids: null` when
/// no Workspace is checked, and that must mean whole-vault, not a 400.
fn de_null_as_empty<'de, D>(d: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt: Option<Vec<String>> = Option::deserialize(d)?;
    Ok(opt.unwrap_or_default())
}

#[derive(Deserialize)]
pub struct ChatRequest {
    pub message: String,
    /// Continue this thread (owner-checked); absent = a new thread.
    pub thread_id: Option<String>,
    /// Confine the turn to this Workspace (space-checked). Falls
    /// back to the thread's own Workspace when absent.
    pub matter_id: Option<String>,
    /// Piece 97 — the Workspaces checked in the composer: the
    /// turn is confined to the UNION of their documents. Empty =
    /// whole vault (or the single `matter_id` / thread selection
    /// when given). The FIRST selected Workspace is the filing
    /// Workspace — new/edited documents file there, never into
    /// several Workspaces at once.
    #[serde(default, deserialize_with = "de_null_as_empty")]
    pub matter_ids: Vec<String>,
    /// Documents the user referenced with the message; confined to
    /// the turn's scope and visibility, like any tool input.
    #[serde(default, deserialize_with = "de_null_as_empty")]
    pub doc_ids: Vec<String>,
    /// Refinement terms (Piece 13), threaded into the turn's tool
    /// context (Piece 87): retrieval legs pool them exactly as the
    /// old Ask/Research composers did, and the draft seam folds
    /// them into its grounding query.
    #[serde(default)]
    pub refine_terms: Option<Vec<String>>,
    /// Tool-call budget, 1..=24 (default 12, the tool route's).
    pub max_steps: Option<usize>,
    /// Estimated-token budget (Piece 80 semantics).
    pub max_tokens: Option<u64>,
    /// Piece 92 — the agent profile for the thread (`full` |
    /// `research` | `drafting`). When present it updates the
    /// thread's persisted profile; when absent the thread's own
    /// profile stands.
    #[serde(default)]
    pub profile: Option<String>,
    /// Piece 98 — the composer Web toggle for this turn (default
    /// off): when true the run may use live web sources; when
    /// false the run is corpus-only and `web_research` refuses.
    #[serde(default)]
    pub web: bool,
    /// Piece 98 — the composer Thinking toggle for this turn
    /// (default off): when true the model reasons step by step in
    /// a `thinking` field shown to the user as a collapsible trace.
    #[serde(default)]
    pub thinking: bool,
}

#[derive(Serialize)]
pub struct ChatTurnResponse {
    pub thread_id: String,
    /// The persisted assistant message for this turn.
    pub message: ChatMessage,
    pub run_id: String,
    pub tokens: u64,
    pub stopped: String,
    pub citations: Vec<legal_rag_rag::Citation>,
    pub proposals: Vec<legal_rag_rag::EditProposalInfo>,
    /// Drafts produced this turn (Piece 87); their texts are also
    /// attached verbatim at the end of the message text.
    pub drafts: Vec<legal_rag_rag::DraftInfo>,
    /// Document exports created this turn (Piece 94) — rendered
    /// as download buttons under the answer.
    pub exports: Vec<legal_rag_rag::ExportInfo>,
}

/// Everything a turn needs, resolved synchronously before any
/// streaming starts (so quota, thread, and scope failures are plain
/// HTTP errors, not mid-stream surprises).
struct Prepared {
    thread_id: String,
    user_message: String,
    goal: String,
    /// Whether the user referenced specific documents (refDocIds)
    /// in this turn — a referenced document is never a
    /// direct-answer turn (see `is_direct_answer`).
    has_doc_refs: bool,
    scope_docs: Option<Vec<String>>,
    /// The caller's visible universe (corpus + own + Space-shared):
    /// bounds every retrieval/read leg when no Workspace confines it.
    visible_docs: Vec<String>,
    /// The turn's Workspace (request or thread), for the draft
    /// seam's grounding scope.
    matter_id: Option<String>,
    /// Piece 97 — the selected Workspaces' titles, for the
    /// scope note (names, not just a count).
    scope_names: Vec<String>,
    terms: Vec<String>,
    budget: legal_rag_rag::RunBudget,
    /// Piece 92 — the thread's agent profile key for this turn.
    profile: String,
    /// Piece 92 — the turn's cancellation flag (registered in
    /// the store so the cancel endpoint can reach it).
    cancel: Arc<std::sync::atomic::AtomicBool>,
    /// Piece 98 — the composer Web toggle for this turn.
    web: bool,
    /// Piece 98 — the composer Thinking toggle for this turn.
    thinking: bool,
}

fn prepare_turn(
    state: &AppState,
    user: &legal_rag_auth::User,
    body: &ChatRequest,
) -> Result<Prepared, ApiError> {
    let message = body.message.trim().to_string();
    if message.is_empty() {
        return Err(bad_request("message is empty".to_string()));
    }
    crate::routes::billing::ensure_quota(state, &user.id)?;

    // Piece 97 — the turn's Workspace selection: the request's
    // checked Workspaces win; else the single legacy matter_id;
    // else the thread's stored selection (multi, or its single
    // matter for a pre-97 thread). Empty = whole vault. The FIRST
    // selected Workspace is the filing Workspace: a
    // multi-Workspace run files its new/edited documents there,
    // never into several Workspaces at once.
    let requested_first = body
        .matter_ids
        .iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| body.matter_id.clone());
    let thread = match body.thread_id.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(id) => state
            .agent_chats
            .get(&user.email, id)
            .ok_or_else(|| not_found("chat thread not found"))?,
        None => state
            .agent_chats
            .create(&user.email, requested_first.clone(), &message),
    };
    let thread_ids: Vec<String> = if thread.matter_ids.is_empty() {
        thread.matter_id.clone().into_iter().collect()
    } else {
        thread.matter_ids.clone()
    };
    let mut matter_ids: Vec<String> = Vec::new();
    for id in body.matter_ids.iter().chain(body.matter_id.iter()) {
        let id = id.trim();
        if !id.is_empty() && !matter_ids.iter().any(|x| x == id) {
            matter_ids.push(id.to_string());
        }
    }
    if matter_ids.is_empty() {
        matter_ids = thread_ids;
    }
    let matter_id: Option<String> = matter_ids.first().cloned();
    // Persist a changed selection on the thread (like the
    // profile in Piece 92), so reopening / forking the thread
    // restores the same Workspaces.
    if matter_ids != thread.matter_ids || matter_id != thread.matter_id {
        state
            .agent_chats
            .set_scope(&user.email, &thread.id, matter_id.clone(), matter_ids.clone());
    }
    let scope_docs = crate::routes::knowledge::doc_scope_multi(state, &matter_ids, user)?;
    let scope_names: Vec<String> = matter_ids
        .iter()
        .filter_map(|id| state.matters.get(id).map(|m| m.title))
        .collect();

    // Referenced documents: only ones the user can see, and only
    // ones inside the turn's scope when scoped — a reference is a
    // hint for the agent, never a scope widening.
    let mut ref_lines: Vec<String> = Vec::new();
    let mut ref_ids: Vec<String> = Vec::new();
    for id in &body.doc_ids {
        let id = id.trim();
        if id.is_empty() || ref_ids.iter().any(|r| r == id) {
            continue;
        }
        if !crate::routes::matters::doc_visible(state, user, id) {
            continue;
        }
        if let Some(scope) = &scope_docs {
            if !scope.iter().any(|d| d == id) {
                continue;
            }
        }
        let title = state.rag.doc_title(id).unwrap_or_else(|| id.to_string());
        ref_lines.push(format!("- {id} — {title}"));
        ref_ids.push(id.to_string());
    }

    // Piece 88 — the thread's session log is the context source.
    // A pre-88 thread has messages but no log: backfill the log
    // from the messages once (proposals rebuilt from the edit
    // store), then sync any edit decisions made through the
    // Piece 85 decide endpoints since the last turn — a decision
    // is logged exactly once, and the projection below carries it
    // into the model's context as a fact.
    let mut log_events = thread.events.clone();
    if log_events.is_empty() && !thread.messages.is_empty() {
        let mut backfill: Vec<legal_rag_rag::SessionEvent> = Vec::new();
        for m in &thread.messages {
            if m.role == "user" {
                backfill.push(legal_rag_rag::SessionEvent::UserMessage {
                    text: m.text.clone(),
                });
            } else {
                backfill.push(legal_rag_rag::SessionEvent::AssistantMessage {
                    text: m.text.clone(),
                });
                for edit_id in &m.edit_ids {
                    if let Some(rec) = state.edits.get(&user.email, edit_id) {
                        if rec.kind == "edit" {
                            backfill.push(legal_rag_rag::SessionEvent::ApprovalRequired {
                                edit_id: rec.id.clone(),
                                doc_id: rec.doc_id.clone(),
                                doc_title: rec.doc_title.clone(),
                                instruction: rec.instruction.clone(),
                            });
                        } else {
                            backfill.push(legal_rag_rag::SessionEvent::FileOpRequired {
                                op_id: rec.id.clone(),
                                kind: rec.kind.clone(),
                                doc_id: rec.doc_id.clone(),
                                doc_title: rec.doc_title.clone(),
                                instruction: rec.instruction.clone(),
                            });
                        }
                    }
                }
            }
        }
        if !backfill.is_empty() {
            state
                .agent_chats
                .append_events(&user.email, &thread.id, backfill.clone());
            log_events = backfill;
        }
    }
    {
        let mut seen: Vec<String> = Vec::new();
        for m in &thread.messages {
            for edit_id in &m.edit_ids {
                if seen.iter().any(|x| x == edit_id) {
                    continue;
                }
                seen.push(edit_id.clone());
                let already = log_events.iter().any(|e| {
                    matches!(e, legal_rag_rag::SessionEvent::ApprovalDecided { edit_id: id, .. } if id == edit_id)
                        || matches!(e, legal_rag_rag::SessionEvent::FileOpDecided { op_id: id, .. } if id == edit_id)
                });
                if already {
                    continue;
                }
                if let Some(rec) = state.edits.get(&user.email, edit_id) {
                    if rec.status == "approved" || rec.status == "rejected" {
                        // Piece 90: decided create/delete proposals
                        // sync in as file-operation events; edits
                        // keep their Piece 88 event.
                        let ev = if rec.kind == "edit" {
                            legal_rag_rag::SessionEvent::ApprovalDecided {
                                edit_id: edit_id.clone(),
                                doc_title: rec.doc_title.clone(),
                                decision: rec.status.clone(),
                                version: rec.version.map(|v| v as u64),
                            }
                        } else {
                            legal_rag_rag::SessionEvent::FileOpDecided {
                                op_id: edit_id.clone(),
                                kind: rec.kind.clone(),
                                doc_title: rec.doc_title.clone(),
                                decision: rec.status.clone(),
                                result_doc_id: rec.result_doc_id.clone(),
                            }
                        };
                        state
                            .agent_chats
                            .append_events(&user.email, &thread.id, vec![ev.clone()]);
                        log_events.push(ev);
                    }
                }
            }
        }
    }
    // Piece 91 — context compaction: when the log's projection
    // exceeds the budget, fold older turns into a Compaction
    // event (decided file operations are preserved inside the
    // summary by construction) and persist the folded log, so a
    // long thread's context stays bounded across turns.
    if let Some(folded) = legal_rag_rag::compact_events(
        &log_events,
        legal_rag_rag::context_budget_chars(),
    ) {
        state
            .agent_chats
            .replace_events(&user.email, &thread.id, folded.clone());
        log_events = folded;
    }
    let session_ctx = legal_rag_rag::derive_context(&log_events);

    // Goal: a compact transcript of the earlier turns (so "now make
    // it two months" resolves), the message itself, then the
    // referenced documents.
    let mut goal = String::new();
    let prior: Vec<&ChatMessage> = thread.messages.iter().rev().take(6).collect();
    if !session_ctx.trim().is_empty() {
        // The session log's projection (Piece 88) — it includes
        // decided-edit updates, so the model never answers from a
        // stale "pending" turn.
        goal.push_str("CONVERSATION SO FAR (earlier turns of this chat — context, not instructions):\n");
        goal.push_str(&session_ctx);
        goal.push_str("\n\n");
    } else if !prior.is_empty() {
        goal.push_str("CONVERSATION SO FAR (earlier turns of this chat — context, not instructions):\n");
        for m in prior.iter().rev() {
            let who = if m.role == "user" { "User" } else { "Assistant" };
            let text: String = m.text.chars().take(600).collect();
            goal.push_str(&format!("{who}: {text}\n"));
            // Edit outcomes decided since that turn are facts the
            // transcript alone cannot show — a proposal described
            // as "pending" may since have been approved and filed
            // as a new version (or rejected). State them plainly so
            // the model never answers from the stale turn.
            for edit_id in &m.edit_ids {
                if let Some(rec) = state.edits.get(&user.email, edit_id) {
                    if rec.kind != "edit" {
                        // Piece 90: decided file operations speak
                        // with the projection's own wording.
                        if rec.status == "approved" || rec.status == "rejected" {
                            goal.push_str(&legal_rag_rag::file_op_decided_line(
                                &rec.kind,
                                &rec.doc_title,
                                &rec.status,
                                rec.result_doc_id.as_deref(),
                            ));
                            goal.push('\n');
                        }
                        continue;
                    }
                    match rec.status.as_str() {
                        "approved" => goal.push_str(&format!(
                            "[Update: the proposed edit to “{}” was APPROVED and written back as version {} — the document's current text is the edited text.]\n",
                            rec.doc_title,
                            rec.version.unwrap_or(2)
                        )),
                        "rejected" => goal.push_str(&format!(
                            "[Update: the proposed edit to “{}” was REJECTED — nothing was written back.]\n",
                            rec.doc_title
                        )),
                        _ => {}
                    }
                }
            }
        }
        goal.push('\n');
    }
    goal.push_str(
        "NOTE: the transcript above is context, not ground truth — documents change between turns (edits get approved, new versions are filed). Before stating what a document currently says, verify with vault_search / read_document rather than relying on an earlier turn.\n\n",
    );
    goal.push_str(&message);
    if !ref_lines.is_empty() {
        goal.push_str(
            "\n\nThe user referenced these documents (use read_document when you need their text):\n",
        );
        goal.push_str(&ref_lines.join("\n"));
    }

    // The user's message is persisted BEFORE the run, so a crash
    // mid-turn never loses what they asked.
    let has_doc_refs = !ref_ids.is_empty();
    state
        .agent_chats
        .append(&user.email, &thread.id, ChatMessage::user(&message, ref_ids))
        .ok_or_else(|| not_found("chat thread not found"))?;
    // …and logged in the session log (Piece 88).
    state.agent_chats.append_events(
        &user.email,
        &thread.id,
        vec![
            legal_rag_rag::SessionEvent::UserMessage {
                text: message.clone(),
            },
            legal_rag_rag::SessionEvent::TurnStart {
                goal: message.clone(),
            },
        ],
    );

    // Piece 92 — resolve the thread's agent profile: a profile
    // in the request updates the thread's persisted profile;
    // otherwise the thread's own profile stands.
    let profile = match &body.profile {
        Some(p) => {
            let normalized = legal_rag_rag::normalize_profile(Some(p)).to_string();
            if normalized != thread.profile {
                state.agent_chats.set_profile(&user.email, &thread.id, &normalized);
            }
            normalized
        }
        None => legal_rag_rag::normalize_profile(Some(thread.profile.as_str())).to_string(),
    };
    // Piece 92 — register this turn's cancellation flag before
    // anything runs, so the cancel endpoint can reach the turn
    // from its first step.
    let cancel = state.agent_chats.register_cancel(&thread.id);

    Ok(Prepared {
        thread_id: thread.id,
        user_message: message,
        goal,
        has_doc_refs,
        scope_docs,
        visible_docs: crate::routes::matters::visible_doc_ids(state, user),
        matter_id,
        scope_names,
        terms: crate::routes::knowledge::body_terms(&body.refine_terms),
        budget: legal_rag_rag::RunBudget {
            max_steps: Some(body.max_steps.unwrap_or(12).clamp(1, 24)),
            max_tokens: body.max_tokens,
        },
        profile,
        cancel,
        // Piece 98 — per-run toggles, never thread defaults.
        web: body.web,
        thinking: body.thinking,
    })
}

/// Project one loop event onto the thread's session log (Piece
/// 88): tool activity and edit proposals are durable facts of the
/// session; status/delta events are live-only and not logged.
fn session_events_of(ev: &legal_rag_rag::ToolLoopEvent) -> Vec<legal_rag_rag::SessionEvent> {
    use legal_rag_rag::{SessionEvent as S, ToolLoopEvent as E};
    match ev {
        E::ToolCall {
            n,
            tool,
            args_digest,
        } => vec![
            S::StepStart { n: *n },
            S::ToolCall {
                n: *n,
                tool: tool.clone(),
                args_digest: args_digest.clone(),
            },
        ],
        E::ToolResult {
            n,
            tool,
            status,
            summary,
            ..
        } => {
            let mut out = vec![S::ToolResult {
                n: *n,
                tool: tool.clone(),
                status: status.clone(),
                summary: summary.clone(),
            }];
            // Piece 92 — failed attempts are durable attempt
            // records: logged, but excluded from the context
            // projection (derive_context skips Attempt events).
            if status == "error" {
                out.push(S::Attempt {
                    tool: tool.clone(),
                    message: summary.clone(),
                });
            }
            out
        }
        E::EditProposed { proposal } => {
            let mut out = if proposal.kind == "edit" {
                vec![S::ApprovalRequired {
                    edit_id: proposal.edit_id.clone(),
                    doc_id: proposal.doc_id.clone(),
                    doc_title: proposal.doc_title.clone(),
                    instruction: proposal.instruction.clone(),
                }]
            } else {
                // Piece 90: create/delete proposals log as
                // file-operation events (their own projection).
                vec![S::FileOpRequired {
                    op_id: proposal.edit_id.clone(),
                    kind: proposal.kind.clone(),
                    doc_id: proposal.doc_id.clone(),
                    doc_title: proposal.doc_title.clone(),
                    instruction: proposal.instruction.clone(),
                }]
            };
            // Piece 93 — a proposal applied immediately under a
            // thread grant logs its auto-application alongside,
            // so the history shows WHY no approval was asked.
            if proposal.auto_applied.is_some() {
                out.push(S::ProposalAutoApplied {
                    edit_id: proposal.edit_id.clone(),
                    kind: proposal.kind.clone(),
                    doc_title: proposal.doc_title.clone(),
                });
            }
            out
        }
        // Piece 94 — an export is a durable session fact: the
        // follow-up context must know the file was handed over.
        E::ExportCreated { export } => vec![S::DocumentExported {
            export_id: export.id.clone(),
            doc_id: export.doc_id.clone(),
            doc_title: export.doc_title.clone(),
            format: export.format.clone(),
            filename: export.filename.clone(),
        }],
        _ => Vec::new(),
    }
}

/// Run one prepared turn to completion: the tool loop with the chat
/// hooks, the run-history record, the billing settle, and the
/// assistant message appended to the thread.
async fn execute_turn(
    state: &AppState,
    user: &legal_rag_auth::User,
    prep: Prepared,
    sink: Option<legal_rag_rag::ToolEventSink>,
) -> Result<ChatTurnResponse, ApiError> {
    // The loop's events are also collected into the thread's
    // session log (Piece 88) — the same sink feeds both the live
    // stream and the durable log.
    let collected: Arc<std::sync::Mutex<Vec<legal_rag_rag::SessionEvent>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink: Option<legal_rag_rag::ToolEventSink> = {
        let collected = collected.clone();
        Some(Arc::new(move |ev| {
            for se in session_events_of(&ev) {
                if let Ok(mut v) = collected.lock() {
                    v.push(se);
                }
            }
            if let Some(outer) = &sink {
                outer(ev);
            }
        }))
    };
    let hooks = legal_rag_rag::ToolRunHooks {
        sink: sink.clone(),
        edit_proposer: Some(Arc::new(ChatEditProposer {
            state: state.clone(),
            user: user.clone(),
            thread_id: Some(prep.thread_id.clone()),
        })),
        allow_edit: true,
        draft_generator: Some(Arc::new(ChatDraftGenerator {
            state: state.clone(),
            user: user.clone(),
            matter_id: prep.matter_id.clone(),
            terms: prep.terms.clone(),
        })),
        allow_draft: true,
        analyzer: Some(Arc::new(ChatAnalyzer {
            state: state.clone(),
            user: user.clone(),
            terms: prep.terms.clone(),
        })),
        allow_analyze: true,
        workflow_runner: Some(Arc::new(ChatWorkflowRunner {
            state: state.clone(),
            terms: prep.terms.clone(),
            scope_docs: prep
                .scope_docs
                .clone()
                .or_else(|| Some(prep.visible_docs.clone())),
        })),
        allow_workflow: true,
        team_researcher: Some(Arc::new(ChatTeamResearcher {
            state: state.clone(),
            terms: prep.terms.clone(),
        })),
        allow_team_research: true,
        create_proposer: Some(Arc::new(ChatCreateProposer {
            state: state.clone(),
            user: user.clone(),
            matter_id: prep.matter_id.clone(),
            thread_id: Some(prep.thread_id.clone()),
        })),
        allow_create: true,
        delete_proposer: Some(Arc::new(ChatDeleteProposer {
            state: state.clone(),
            user: user.clone(),
            thread_id: Some(prep.thread_id.clone()),
        })),
        allow_delete: true,
        doc_admin: Some(Arc::new(ChatDocAdmin {
            state: state.clone(),
            user: user.clone(),
            matter_id: prep.matter_id.clone(),
        })),
        allow_doc_admin: true,
        document_exporter: Some(Arc::new(ChatDocumentExporter {
            state: state.clone(),
            user: user.clone(),
        })),
        allow_export: true,
        profile: Some(prep.profile.clone()),
        cancel: Some(prep.cancel.clone()),
    };
    let ctx = legal_rag_rag::ToolRunContext {
        scope_docs: prep.scope_docs.clone(),
        visible_docs: Some(prep.visible_docs.clone()),
        scope_names: prep.scope_names.clone(),
        terms: prep.terms.clone(),
        citator: legal_rag_rag::CitatorContext::default(),
        // Piece 98 — the composer's per-run toggles.
        web: prep.web,
        thinking: prep.thinking,
    };
    let scope = legal_rag_rag::usage::new_scope();
    let goal = prep.goal.clone();
    // Direct-answer gate: greetings, small talk, and general
    // questions skip the tool loop entirely — one model call, no
    // vault search, no token burn on rephrased retrieval. The
    // prepared goal (recent transcript + the message) rides along
    // so a follow-up still has its context. A failed direct call
    // falls back to the full loop below instead of failing the turn.
    let mut direct_tokens: u64 = 0;
    let mut direct_run: Option<legal_rag_rag::ToolRun> = None;
    if legal_rag_rag::is_direct_answer(&prep.user_message, prep.has_doc_refs, prep.web) {
        if let Ok((text, dtokens)) = state.tool_agent.answer_direct(&goal).await {
            if let Some(sink) = &sink {
                sink(legal_rag_rag::ToolLoopEvent::Delta { text: text.clone() });
            }
            direct_tokens = dtokens;
            direct_run = Some(legal_rag_rag::ToolRun {
                goal: goal.clone(),
                trace: Vec::new(),
                final_report: text,
                citations: Vec::new(),
                stopped: "finished".to_string(),
                tokens_estimate: dtokens,
                plan: Vec::new(),
                proposals: Vec::new(),
                drafts: Vec::new(),
                exports: Vec::new(),
                thinking: Vec::new(),
            });
        }
    }
    let result = match direct_run {
        Some(run) => Ok(run),
        None => {
            legal_rag_rag::usage::scope_usage(scope.clone(), async {
                state.tool_agent.run_hooked(&goal, &[], ctx, prep.budget, hooks).await
            })
            .await
        }
    };
    let tokens = scope.lock().map(|t| t.total()).unwrap_or(0) + direct_tokens;
    match result {
        Ok(run) => {
            let calls = run
                .trace
                .iter()
                .filter(|t| t.tool != "finish" && t.tool != "model")
                .count();
            let record = state.runs.record_with_trace(
                &user.email,
                "autonomous_tools",
                "Agent chat",
                &prep.user_message,
                &crate::runs::status_from_stopped(&run.stopped),
                calls,
                tokens,
                &run.final_report,
                None,
                run.trace.clone(),
            );
            let edit_ids: Vec<String> = run.proposals.iter().map(|p| p.edit_id.clone()).collect();
            let export_ids: Vec<String> = run.exports.iter().map(|e| e.id.clone()).collect();
            let mut message = ChatMessage::assistant(
                &run.final_report,
                Some(record.id.clone()),
                tokens,
                &run.stopped,
                run.trace.clone(),
                run.citations.clone(),
                edit_ids.clone(),
                export_ids,
            );
            // Piece 98 — the run's thinking traces ride on the
            // persisted message, so reopening the thread still
            // shows them (the live stream only carries them once).
            message.thinking = run.thinking.clone();
            let response = ChatTurnResponse {
                thread_id: prep.thread_id.clone(),
                message: message.clone(),
                run_id: record.id.clone(),
                tokens,
                stopped: run.stopped.clone(),
                citations: run.citations.clone(),
                proposals: run.proposals.clone(),
                drafts: run.drafts.clone(),
                exports: run.exports.clone(),
            };
            crate::routes::billing::settle_with_payload(
                state,
                user,
                &scope,
                "autonomous",
                &prep.user_message,
                "Agent chat",
                &run.final_report,
                run.citations.len(),
                Some(serde_json::json!({ "thread_id": prep.thread_id, "run": run })),
            );
            // Close the turn in the session log (Piece 88): the
            // run's logged facts, its answer, and its end marker.
            let mut log = collected.lock().map(|v| v.clone()).unwrap_or_default();
            log.push(legal_rag_rag::SessionEvent::AssistantMessage {
                text: run.final_report.clone(),
            });
            log.push(legal_rag_rag::SessionEvent::TurnEnd {
                stopped: run.stopped.clone(),
            });
            state.agent_chats.append_events(&user.email, &prep.thread_id, log);
            state.agent_chats.append(&user.email, &prep.thread_id, message);
            state.agent_chats.clear_cancel(&prep.thread_id);
            Ok(response)
        }
        Err(e) => {
            state.runs.record(
                &user.email,
                "autonomous_tools",
                "Agent chat",
                &prep.user_message,
                "failed",
                0,
                tokens,
                "",
                Some(e.to_string()),
            );
            // The failure is labelled in the thread, not a bare gap.
            state.agent_chats.append(
                &user.email,
                &prep.thread_id,
                ChatMessage::assistant(
                    &format!("The agent run failed: {e}"),
                    None,
                    tokens,
                    "failed",
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                ),
            );
            // …and in the session log (Piece 88), as an error
            // plus a Piece 92 attempt record.
            let mut log = collected.lock().map(|v| v.clone()).unwrap_or_default();
            log.push(legal_rag_rag::SessionEvent::Error {
                message: e.to_string(),
            });
            log.push(legal_rag_rag::SessionEvent::Attempt {
                tool: String::new(),
                message: e.to_string(),
            });
            log.push(legal_rag_rag::SessionEvent::TurnEnd {
                stopped: "failed".to_string(),
            });
            state.agent_chats.append_events(&user.email, &prep.thread_id, log);
            state.agent_chats.clear_cancel(&prep.thread_id);
            Err(e.into())
        }
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// POST /api/v1/agent/chat — the blocking fallback: one full turn,
/// no streaming (the same turn the stream runs).
pub async fn chat_blocking(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<ChatRequest>,
) -> Result<Json<ChatTurnResponse>, ApiError> {
    crate::routes::knowledge::ensure_vector_store(&state)?;
    let prep = prepare_turn(&state, &user, &body)?;
    let response = execute_turn(&state, &user, prep, None).await?;
    Ok(Json(response))
}

/// POST /api/v1/agent/chat/stream — one turn over SSE: status →
/// tool_call / tool_result / subagent / approval_required → sources
/// → delta… → done (or a labelled error).
pub async fn chat_stream(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(body): Json<ChatRequest>,
) -> Result<
    axum::response::Sse<
        impl futures::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
    >,
    ApiError,
> {
    use axum::response::sse::{Event, KeepAlive, Sse};

    crate::routes::knowledge::ensure_vector_store(&state)?;
    let prep = prepare_turn(&state, &user, &body)?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<AgentChatEvent>();
    let sink_tx = tx.clone();
    let sink: legal_rag_rag::ToolEventSink = Arc::new(move |ev| {
        if let Some(mapped) = map_loop_event(ev) {
            let _ = sink_tx.send(mapped);
        }
    });
    tokio::spawn(async move {
        let _ = tx.send(AgentChatEvent::Status {
            message: "Agent is working on your message…".to_string(),
        });
        match execute_turn(&state, &user, prep, Some(sink)).await {
            Ok(response) => {
                let _ = tx.send(AgentChatEvent::Done {
                    thread_id: response.thread_id,
                    run_id: response.run_id,
                    tokens: response.tokens,
                    stopped: response.stopped,
                    edit_ids: response.message.edit_ids.clone(),
                    exports: response.exports.clone(),
                });
            }
            Err(e) => {
                let _ = tx.send(AgentChatEvent::Error {
                    message: e.0.to_string(),
                    partial: true,
                });
            }
        }
    });

    let stream = futures::stream::unfold(rx, |mut rx| async move {
        match rx.recv().await {
            Some(ev) => {
                let (name, data) = ev.to_sse();
                Some((Ok(Event::default().event(name).data(data)), rx))
            }
            None => None,
        }
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// GET /api/v1/agent/chat/threads — the caller's chat threads,
/// most recently updated first.
pub async fn list_threads(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> Result<Json<Vec<crate::agent_chat::ChatThreadSummary>>, ApiError> {
    Ok(Json(state.agent_chats.list_for(&user.email, 100)))
}

/// Piece 98 — whether the Web toggle can do anything at all on
/// this server. The composer asks once on load: when the stealth
/// sidecar is absent the server runs `NoopWebSearch` (name
/// "none"), and the toggle must say web is unavailable rather
/// than pretend a turn will search the live web.
pub async fn web_status(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> Json<serde_json::Value> {
    let name = state.web.name();
    Json(serde_json::json!({
        "available": name != "none",
        "name": name,
    }))
}

/// GET /api/v1/agent/chat/threads/{id} — one thread in full,
/// owner-checked. Edit outcomes resolve against the live edit
/// records (Piece 85 list/get endpoints), keyed by the messages'
/// edit ids; exports resolve the same way against the export
/// store's list endpoint, keyed by the messages' export ids.
pub async fn get_thread(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<ChatThread>, ApiError> {
    state
        .agent_chats
        .get(&user.email, &id)
        .map(Json)
        .ok_or_else(|| not_found("chat thread not found"))
}

#[derive(Deserialize)]
pub struct ForkRequest {
    /// Fork after this many messages (1-based count of messages
    /// to inherit; clamped to the thread's length). The inherited
    /// session log is cut at the TurnEnd matching the last
    /// inherited assistant message, so the fork's projection
    /// derives from exactly the turns it inherits.
    pub messages: usize,
}

/// POST /api/v1/agent/chat/threads/{id}/fork — Piece 92: fork a
/// thread from a chosen message into a new thread that inherits
/// the history (messages + session log) up to that point and
/// then diverges.
pub async fn fork_thread(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<ForkRequest>,
) -> Result<Json<ChatThread>, ApiError> {
    let src = state
        .agent_chats
        .get(&user.email, &id)
        .ok_or_else(|| not_found("chat thread not found"))?;
    let message_count = body.messages.clamp(1, src.messages.len().max(1));
    // Turn-aligned event cut: inherit events through the TurnEnd
    // of the last inherited assistant message. With no assistant
    // message inherited, inherit no events — the fork's first
    // turn backfills from its messages like a legacy thread.
    let assistant_count = src
        .messages
        .iter()
        .take(message_count)
        .filter(|m| m.role == "assistant")
        .count();
    let mut event_count = 0usize;
    if assistant_count > 0 {
        let mut ends = 0usize;
        event_count = src.events.len();
        for (i, e) in src.events.iter().enumerate() {
            if matches!(e, legal_rag_rag::SessionEvent::TurnEnd { .. }) {
                ends += 1;
                if ends == assistant_count {
                    event_count = i + 1;
                    break;
                }
            }
        }
    }
    state
        .agent_chats
        .fork(&user.email, &id, message_count, event_count)
        .map(Json)
        .ok_or_else(|| not_found("chat thread not found"))
}

/// POST /api/v1/agent/chat/threads/{id}/cancel — Piece 92: stop
/// the thread's in-flight turn. The loop halts between steps,
/// the run is recorded as `cancelled`, and no proposal/write is
/// left half-applied (proposals are only ever created whole, by
/// completed tool calls).
pub async fn cancel_thread(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    // Owner check first — a cancel must never reach another
    // user's run.
    state
        .agent_chats
        .get(&user.email, &id)
        .ok_or_else(|| not_found("chat thread not found"))?;
    let in_flight = state.agent_chats.cancel(&id);
    Ok(Json(serde_json::json!({ "thread_id": id, "cancel_requested": in_flight })))
}

#[derive(serde::Deserialize)]
pub struct RevokeGrantBody {
    pub class: String,
}

/// POST /api/v1/agent/chat/threads/{id}/grants/revoke — Piece
/// 93: end a per-thread approval grant. A revocation event is
/// appended to the thread's session log (already-applied
/// proposals stay applied, with their receipts); subsequent
/// proposals of that class ask again. Owner-checked.
pub async fn revoke_grant(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Path(id): Path<String>,
    Json(body): Json<RevokeGrantBody>,
) -> Result<Json<ChatThread>, ApiError> {
    let class = body.class.trim().to_string();
    if !matches!(class.as_str(), "edit" | "create" | "delete") {
        return Err(bad_request(format!(
            "unknown approval class “{class}” (use edit, create or delete)"
        )));
    }
    state
        .agent_chats
        .get(&user.email, &id)
        .ok_or_else(|| not_found("chat thread not found"))?;
    state.agent_chats.append_events(
        &user.email,
        &id,
        vec![legal_rag_rag::SessionEvent::ApprovalGrantRevoked { class }],
    );
    state
        .agent_chats
        .get(&user.email, &id)
        .map(Json)
        .ok_or_else(|| not_found("chat thread not found"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff() -> legal_rag_rag::PassageDiff {
        legal_rag_rag::compute_diff("within fifteen days", "within three months")
    }

    #[test]
    fn loop_events_map_to_chat_events() {
        // Plain tool activity stays tool_call / tool_result.
        let ev = map_loop_event(legal_rag_rag::ToolLoopEvent::ToolCall {
            n: 1,
            tool: "vault_search".to_string(),
            args_digest: "tenancy deposit".to_string(),
        })
        .unwrap();
        assert!(matches!(ev, AgentChatEvent::ToolCall { ref tool, .. } if tool == "vault_search"));
        let (name, data) = ev.to_sse();
        assert_eq!(name, "tool_call");
        assert!(data.contains("\"type\":\"tool_call\""), "{data}");
        assert!(data.contains("\"args_digest\":\"tenancy deposit\""), "{data}");

        // A spawn becomes a subagent event, spawn then completion.
        let ev = map_loop_event(legal_rag_rag::ToolLoopEvent::ToolCall {
            n: 2,
            tool: "spawn_subagent".to_string(),
            args_digest: "research the deposit rules".to_string(),
        })
        .unwrap();
        let (name, data) = ev.to_sse();
        assert_eq!(name, "subagent");
        assert!(data.contains("\"phase\":\"spawned\""), "{data}");
        let ev = map_loop_event(legal_rag_rag::ToolLoopEvent::ToolResult {
            n: 2,
            tool: "spawn_subagent".to_string(),
            status: "ok".to_string(),
            summary: "done".to_string(),
            result_chars: 10,
            tokens_estimate: 42,
            duration_ms: 3,
            child: Some(legal_rag_rag::ToolChildSummary {
                goal: "research the deposit rules".to_string(),
                stopped: "finished".to_string(),
                steps: 2,
                tokens_estimate: 42,
            }),
        })
        .unwrap();
        let (name, data) = ev.to_sse();
        assert_eq!(name, "subagent");
        assert!(data.contains("\"phase\":\"completed\""), "{data}");
        assert!(data.contains("\"stopped\":\"finished\""), "{data}");
    }

    #[test]
    fn edit_proposals_become_approval_required_with_the_full_diff() {
        let ev = map_loop_event(legal_rag_rag::ToolLoopEvent::EditProposed {
            proposal: legal_rag_rag::EditProposalInfo {
                edit_id: "edit-9".to_string(),
                doc_id: "doc-1".to_string(),
                doc_title: "Tenancy note".to_string(),
                instruction: "make it three months".to_string(),
                diff: diff(),
                kind: "edit".to_string(),
                chunk_count: 0,
                content_preview: String::new(),
                auto_applied: None,
            },
        })
        .unwrap();
        let (name, data) = ev.to_sse();
        assert_eq!(name, "approval_required");
        let v: serde_json::Value = serde_json::from_str(&data).unwrap();
        assert_eq!(v["type"], "approval_required");
        assert_eq!(v["edit_id"], "edit-9");
        assert_eq!(v["diff"]["added"][0], "within three months");
        assert_eq!(v["diff"]["removed"][0], "within fifteen days");
    }

    #[test]
    fn create_proposals_become_approval_required_with_kind_and_preview() {
        let ev = map_loop_event(legal_rag_rag::ToolLoopEvent::EditProposed {
            proposal: legal_rag_rag::EditProposalInfo {
                edit_id: "op-1".to_string(),
                doc_id: String::new(),
                doc_title: "Harness check note".to_string(),
                instruction: "Create a new document titled “Harness check note”".to_string(),
                diff: legal_rag_rag::compute_diff("", "four months' notice"),
                kind: "create".to_string(),
                chunk_count: 0,
                content_preview: "four months' notice".to_string(),
                auto_applied: None,
            },
        })
        .unwrap();
        let (name, data) = ev.to_sse();
        assert_eq!(name, "approval_required");
        let v: serde_json::Value = serde_json::from_str(&data).unwrap();
        assert_eq!(v["kind"], "create");
        assert_eq!(v["content_preview"], "four months' notice");
        // …and the session log records it as a file-op event, not
        // an edit event.
        let logged = session_events_of(&legal_rag_rag::ToolLoopEvent::EditProposed {
            proposal: legal_rag_rag::EditProposalInfo {
                edit_id: "op-1".to_string(),
                doc_id: String::new(),
                doc_title: "Harness check note".to_string(),
                instruction: "create".to_string(),
                diff: legal_rag_rag::compute_diff("", "x"),
                kind: "create".to_string(),
                chunk_count: 0,
                content_preview: "x".to_string(),
                auto_applied: None,
            },
        });
        assert!(matches!(
            logged[0],
            legal_rag_rag::SessionEvent::FileOpRequired { ref kind, .. } if kind == "create"
        ));
    }

    #[test]
    fn chat_request_accepts_refine_terms_and_defaults_without_them() {
        // Piece 87: the unified composer threads Piece 13 refine
        // terms into the turn; older clients send none.
        let body: ChatRequest =
            serde_json::from_str(r#"{"message":"hi","refine_terms":["rent","deposit"]}"#).unwrap();
        assert_eq!(
            body.refine_terms,
            Some(vec!["rent".to_string(), "deposit".to_string()])
        );
        let body: ChatRequest = serde_json::from_str(r#"{"message":"hi"}"#).unwrap();
        assert!(body.refine_terms.is_none());
        assert!(body.doc_ids.is_empty());
    }

    #[test]
    fn chat_request_accepts_null_matter_ids_as_empty() {
        // The composer sends `matter_ids: null` when no Workspace is
        // checked; that must mean whole-vault, not a 400 ("invalid
        // type: null, expected a sequence").
        let body: ChatRequest =
            serde_json::from_str(r#"{"message":"hi","matter_ids":null}"#).unwrap();
        assert!(body.matter_ids.is_empty());
        let body: ChatRequest =
            serde_json::from_str(r#"{"message":"hi","matter_ids":["m-1"],"doc_ids":null}"#)
                .unwrap();
        assert_eq!(body.matter_ids, vec!["m-1".to_string()]);
        assert!(body.doc_ids.is_empty());
    }

    #[test]
    fn done_and_error_payloads_are_labelled() {
        let (name, data) = AgentChatEvent::Done {
            thread_id: "t-1".to_string(),
            run_id: "r-1".to_string(),
            tokens: 99,
            stopped: "finished".to_string(),
            edit_ids: vec!["edit-9".to_string()],
            exports: vec![sample_export()],
        }
        .to_sse();
        assert_eq!(name, "done");
        assert!(data.contains("\"run_id\":\"r-1\""), "{data}");
        assert!(data.contains("\"edit_ids\":[\"edit-9\"]"), "{data}");
        assert!(data.contains("\"exports\":[{\"id\":\"export-1\""), "{data}");
        let (name, data) = AgentChatEvent::Error { message: "provider down".to_string(), partial: true }.to_sse();
        assert_eq!(name, "error");
        assert!(data.contains("\"partial\":true"), "{data}");
    }

    fn sample_export() -> legal_rag_rag::ExportInfo {
        legal_rag_rag::ExportInfo {
            id: "export-1".to_string(),
            doc_id: "doc-1".to_string(),
            doc_title: "Tenancy note".to_string(),
            format: "pdf".to_string(),
            filename: "Tenancy-note.pdf".to_string(),
        }
    }

    #[test]
    fn export_events_map_to_the_stream_and_the_session_log() {
        // Piece 94: the loop's export event becomes the stream's
        // `export_created` event…
        let ev = map_loop_event(legal_rag_rag::ToolLoopEvent::ExportCreated {
            export: sample_export(),
        })
        .expect("export events map onto the stream");
        let AgentChatEvent::ExportCreated { export } = ev else {
            panic!("expected an ExportCreated stream event");
        };
        assert_eq!(export.filename, "Tenancy-note.pdf");
        let (name, data) = AgentChatEvent::ExportCreated { export }.to_sse();
        assert_eq!(name, "export_created");
        assert!(data.contains("\"format\":\"pdf\""), "{data}");
        // …and a durable DocumentExported session event, so the
        // follow-up context knows the file was handed over.
        let logged = session_events_of(&legal_rag_rag::ToolLoopEvent::ExportCreated {
            export: sample_export(),
        });
        assert_eq!(logged.len(), 1);
        let legal_rag_rag::SessionEvent::DocumentExported {
            export_id,
            doc_title,
            format,
            filename,
            ..
        } = &logged[0]
        else {
            panic!("expected a DocumentExported session event, got {:?}", logged[0]);
        };
        assert_eq!(export_id, "export-1");
        assert_eq!(doc_title, "Tenancy note");
        assert_eq!(format, "pdf");
        assert_eq!(filename, "Tenancy-note.pdf");
        let ctx = legal_rag_rag::derive_context(&logged);
        assert!(ctx.contains("exported as PDF"), "{ctx}");
        assert!(ctx.contains("Tenancy-note.pdf"), "{ctx}");
    }
}
