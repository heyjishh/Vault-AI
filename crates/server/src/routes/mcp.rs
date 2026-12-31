//! `/mcp` — Model Context Protocol server (streamable-HTTP style,
//! single POST endpoint, JSON-RPC 2.0). Exposes the vault to external
//! MCP clients (Claude, IDEs, other agents).
//!
//! Piece 91 — the MCP server serves HARNESS PLUGINS, not
//! hand-written tools: `tools/list` is generated from the harness
//! registry's MCP subset ([`legal_rag_rag::MCP_PLUGINS`] —
//! `vault_search`, `read_document`, `list_workspace`,
//! `graph_query`, `web_research`), and every `tools/call` executes
//! through the same registry admission + hook pipeline the agent
//! loop uses (`ToolAgent::execute_single`: schema → budget → scope
//! pre-hooks, trace + citation post-hooks). The subset is
//! read-only by construction: every write/generative plugin
//! (edit/create/delete/rename/file/draft/workflow/team/analyze/
//! deep_research) and `spawn_subagent` are deliberately NOT
//! exposed over MCP.
//!
//! Auth: the caller's normal bearer token (AuthUser) — an MCP client
//! connects as a user and inherits exactly that user's access, quota
//! included. Disable with LEGAL_RAG_MCP=0.

use axum::extract::State;
use axum::Json;
use legal_rag_auth::{AdminUser, AuthUser};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::ApiError;
use crate::state::AppState;

pub fn mcp_enabled() -> bool {
    std::env::var("LEGAL_RAG_MCP").map(|v| v != "0").unwrap_or(true)
}

/// The MCP tool list, generated from the harness registry so a
/// plugin's name/description/schema can never drift between the
/// agent loop and the MCP surface.
fn tool_defs() -> Value {
    let defs: Vec<Value> = legal_rag_rag::harness::registry()
        .mcp_manifests()
        .iter()
        .map(|p| {
            json!({
                "name": p.id,
                "description": p.description,
                "inputSchema": p.input_schema,
            })
        })
        .collect();
    Value::Array(defs)
}

fn tool_summaries() -> Vec<Value> {
    legal_rag_rag::harness::registry()
        .mcp_manifests()
        .iter()
        .map(|p| json!({ "name": p.id, "description": p.description }))
        .collect()
}

#[derive(Deserialize)]
pub struct RpcRequest {
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

fn rpc_ok(id: &Option<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.clone().unwrap_or(Value::Null), "result": result })
}

fn rpc_err(id: &Option<Value>, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.clone().unwrap_or(Value::Null),
        "error": { "code": code, "message": message }
    })
}

fn tool_text(payload: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": payload.to_string() }],
        "isError": false
    })
}

/// POST /mcp — one JSON-RPC request per call.
pub async fn handle(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Json(req): Json<RpcRequest>,
) -> Result<Json<Value>, ApiError> {
    if !mcp_enabled() {
        return Ok(Json(rpc_err(&req.id, -32000, "MCP server is disabled")));
    }
    let id = req.id.clone();
    let result = match req.method.as_str() {
        "initialize" => Ok(rpc_ok(
            &id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "juris-vault-ai", "version": "1.0.0" }
            }),
        )),
        "notifications/initialized" | "notifications/cancelled" => {
            Ok(rpc_ok(&id, json!({})))
        }
        "ping" => Ok(rpc_ok(&id, json!({}))),
        "tools/list" => Ok(rpc_ok(&id, json!({ "tools": tool_defs() }))),
        "tools/call" => {
            // Degraded gate (I4): MCP tools retrieve from the
            // corpus store; initialize/list/ping still serve.
            crate::routes::knowledge::ensure_vector_store(&state)?;
            let name = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = req.params.get("arguments").cloned().unwrap_or(json!({}));
            match call_tool(&state, &user, name, &args).await {
                Ok(payload) => Ok(rpc_ok(&id, tool_text(payload))),
                Err(msg) => Ok(rpc_err(&id, -32602, &msg)),
            }
        }
        other => Ok(rpc_err(&id, -32601, &format!("method not found: {other}"))),
    };
    result.map(Json)
}

/// Execute one MCP tool call through the harness. Admission is
/// enforced inside `ToolAgent::execute_single` (the read-only MCP
/// subset, execution level); the outcome's trace facts are logged
/// here, and the pipeline's own trace/citation post-hooks have
/// already observed the call.
async fn call_tool(
    state: &AppState,
    user: &legal_rag_auth::User,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    if !legal_rag_rag::harness::registry().mcp_admits(name) {
        return Err(format!(
            "tool '{name}' is not exposed over MCP — the MCP surface serves only the read-only harness plugins ({})",
            legal_rag_rag::MCP_PLUGINS.join(", ")
        ));
    }
    crate::routes::billing::ensure_quota(state, &user.id).map_err(|e| e.0.to_string())?;
    let visible = crate::routes::matters::visible_doc_ids(state, user);
    let out = state.tool_agent.execute_single(name, args.clone(), visible).await;
    tracing::info!(
        tool = name,
        status = %out.status,
        duration_ms = out.duration_ms,
        citations = out.citations.len(),
        "mcp harness tool call"
    );
    if out.status == "error" {
        return Err(out.error.clone().unwrap_or_else(|| out.result_text.clone()));
    }
    Ok(json!({
        "tool": name,
        "status": out.status,
        "result": out.result_text,
        "citations": serde_json::to_value(&out.citations).unwrap_or(json!([])),
    }))
}

/// GET /mcp — connection info for humans and the admin panel.
pub async fn info() -> Json<Value> {
    Json(json!({
        "name": "juris-vault-ai",
        "transport": "streamable-http (single POST endpoint, JSON-RPC 2.0)",
        "endpoint": "/mcp",
        "enabled": mcp_enabled(),
        "auth": "Bearer token (the user's normal API token)",
        "surface": "harness plugins (read-only subset); write plugins are not exposed over MCP",
        "tools": tool_summaries(),
    }))
}

/// GET /api/v1/admin/mcp — admin view of the MCP surface.
pub async fn admin_info(
    State(_state): State<AppState>,
    AdminUser(_admin): AdminUser,
) -> Json<Value> {
    Json(json!({
        "enabled": mcp_enabled(),
        "endpoint": "/mcp",
        "transport": "streamable-http",
        "protocol_version": "2024-11-05",
        "surface": "harness plugins (read-only subset)",
        "tools": tool_summaries(),
    }))
}
