//! Agent APIs: the tool list and execution, the OpenAI-compatible proxy and MCP.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use serde::Deserialize;

use crate::state::AppState;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Agent APIs (MCP + OpenAI-compatible)
        .route("/agent/tools", get(agent_list_tools))
        .route("/agent/execute", post(agent_execute_tool))
        .route("/agent/openai/chat/completions", post(agent_openai_proxy))
        .route("/agent/mcp", post(agent_mcp))
}

/// Caps how many agent tool dispatches can run in parallel so a burst of
/// OpenAI tool-calls cannot exhaust the daemon's resources.
static AGENT_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

// --- Agent APIs (MCP + OpenAI-compatible) ---

/// List all available agent tools in OpenAI function calling format.
async fn agent_list_tools() -> Json<serde_json::Value> {
    let catalog = orca_core::agent_tools::tool_catalog();
    let tools: Vec<serde_json::Value> = catalog
        .iter()
        .map(|t| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                }
            })
        })
        .collect();
    Json(serde_json::json!({ "tools": tools }))
}

#[derive(Deserialize)]
struct AgentExecuteRequest {
    tool: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

/// Execute a single agent tool directly.
async fn agent_execute_tool(
    State(state): State<Arc<AppState>>,
    Json(body): Json<AgentExecuteRequest>,
) -> impl IntoResponse {
    // Cap concurrency so a flood of agent requests can't exhaust the
    // daemon's resources.
    let _permit = match AGENT_SEM.acquire().await {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": "agent pool closed" })),
            );
        }
    };

    match crate::agent::execute_tool(&state, &body.tool, body.arguments).await {
        Ok(result) => (StatusCode::OK, Json(serde_json::json!({ "result": result }))),
        Err(err) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": err }))),
    }
}

/// OpenAI-compatible chat completions endpoint that executes tool calls.
///
/// Accepts requests with tool_calls in messages (as OpenAI sends them)
/// and executes each tool call, returning results in OpenAI response format.
async fn agent_openai_proxy(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    // Extract tool calls from the last assistant message, or from top-level
    let tool_calls = body
        .get("messages")
        .and_then(|m| m.as_array())
        .and_then(|msgs| {
            msgs.iter()
                .rev()
                .find(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
        })
        .and_then(|msg| msg.get("tool_calls"))
        .and_then(|tc| tc.as_array())
        .cloned();

    // Also support direct tool_calls at top level for simpler usage
    let tool_calls = tool_calls.or_else(|| body.get("tool_calls").and_then(|tc| tc.as_array()).cloned());

    let tool_calls = match tool_calls {
        Some(tc) => {
            // Cap tool_calls length so a malicious caller can't force the
            // daemon into an arbitrarily long dispatch loop.
            if tc.len() > 16 {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "error": format!("too many tool_calls: {} (max 16)", tc.len()),
                    })),
                );
            }
            tc
        }
        None => {
            // No tool calls — return the available tools so the caller can use them
            let catalog = orca_core::agent_tools::tool_catalog();
            let tools: Vec<serde_json::Value> = catalog
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();
            return (
                StatusCode::OK,
                Json(serde_json::json!({
                    "id": format!("chatcmpl-orca-{}", uuid_v4()),
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "No tool calls found in request. Available tools returned.",
                        },
                        "finish_reason": "stop",
                    }],
                    "tools": tools,
                })),
            );
        }
    };

    // Execute each tool call
    let mut tool_results = Vec::new();
    for tc in &tool_calls {
        let tool_call_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("unknown");
        let function = tc.get("function").cloned().unwrap_or_default();
        let name = function.get("name").and_then(|v| v.as_str()).unwrap_or("unknown");
        let arguments: serde_json::Value = function
            .get("arguments")
            .and_then(|v| {
                // Arguments can be a JSON string or object
                if let Some(s) = v.as_str() {
                    serde_json::from_str(s).ok()
                } else {
                    Some(v.clone())
                }
            })
            .unwrap_or(serde_json::json!({}));

        // Cap concurrency per tool dispatch. We acquire inside the loop
        // so each tool call waits its turn rather than holding one permit
        // for the whole batch.
        let permit = AGENT_SEM.acquire().await.ok();
        let result = crate::agent::execute_tool(&state, name, arguments).await;
        drop(permit);

        tool_results.push(serde_json::json!({
            "role": "tool",
            "tool_call_id": tool_call_id,
            "content": match &result {
                Ok(v) => serde_json::to_string(v).unwrap_or_default(),
                Err(e) => serde_json::json!({ "error": e }).to_string(),
            },
        }));
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "id": format!("chatcmpl-orca-{}", uuid_v4()),
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": null,
                },
                "finish_reason": "tool_calls",
            }],
            "tool_results": tool_results,
        })),
    )
}

/// MCP protocol versions this server speaks, newest first.
const MCP_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Shown to agents on connect, so they know when Orca is the right tool.
const MCP_INSTRUCTIONS: &str = "Orca runs this machine's containers, compose stacks, Kubernetes and git worktree instances. \
Its pieces: a stack is a compose project (list_stacks); a project's orca.yaml in its folder adds gateway routes (HTTPS \
hostnames), links, hooks, worktree settings and required databases; a workspace (workspace_status) is the team's repo \
with orca-workspace.yaml: shared services, the gateway's domain and certificate, database servers and the team's \
projects; the gateway serves every route at https://<name>.<domain>. Orca's own docs describe all of this for this \
version: call orca_docs, and read the relevant page (orca-yaml, workspaces-reference, databases, gateway, worktrees) \
before writing or changing orca.yaml or orca-workspace.yaml, rather than guessing keys. \
When the developer asks to run or set up one of their team's projects by name (\"spin up billing\"), call workspace_status: \
if a workspace is joined it lists the team's projects; setup_project clones, configures and starts one and returns its URLs. \
Never ask the developer to paste secrets into the chat: fetch_project_secrets fills in what a workspace's secret manager holds, and the rest is filled in on Orca's Workspace page. \
To start a project from a folder with a compose file or orca.yaml, use deploy_project with its path; then list_stacks, \
stack_logs and gateway_routes show how it runs and which https://*.localhost URL serves it. stack_profiles and \
set_stack_profiles switch optional services on and off; read_orca_yaml and write_orca_yaml edit a stack's Orca settings. \
Databases: a project's orca.yaml can require one (requires: database:), and Orca gives it a database and user of its own \
on the workspace's shared server, its own database service, or a server Orca runs. list_databases shows them; \
database_snapshot before risky changes; find_database_services lists projects' own database containers, and \
database_import copies one into its shared database, for moving projects onto shared servers (read orca_docs \
databases first, propose the plan, and snapshot before importing). \
If you work in a git worktree of a project registered with Orca (list_projects, add_project), use instance_up with your \
worktree path to run this branch's code (its own URLs and ports, shared databases), instance_status or instance_env to \
find its URLs and ports, instance_logs to debug, and instance_down when done. Ask for data={\"postgres\": \"own-database\"} \
before running migrations or writing test data, so other worktrees are not affected. Confirm with the user before \
removing anything, importing over a database, or stopping work they did not ask you to stop.";

/// Tools that only read state, so clients may run them without asking.
fn mcp_read_only(name: &str) -> bool {
    name.starts_with("list_")
        || name.starts_with("inspect_")
        || name.starts_with("k8s_list_")
        || matches!(
            name,
            "container_logs"
                | "container_stats"
                | "diagnose_container"
                | "check_port_availability"
                | "system_health"
                | "environment_status"
                | "k8s_status"
                | "k8s_pod_logs"
                | "k8s_get_yaml"
                | "k8s_helm_list"
                | "instance_status"
                | "instance_logs"
                | "instance_env"
                | "stack_logs"
                | "stack_profiles"
                | "read_orca_yaml"
                | "gateway_status"
                | "gateway_routes"
                | "gateway_requests"
                | "identify_ports"
                | "check_workspace"
                | "list_databases"
                | "database_connection"
                | "orca_docs"
                | "find_database_services"
                | "build_status"
                | "workspace_status"
                | "check_for_update"
        )
}

/// A tool call from the built-in assistant, which runs without asking: tools
/// that delete data are refused even if the model names one it wasn't given.
pub(super) async fn assistant_tool(
    state: &Arc<AppState>,
    name: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, String> {
    if deletes_data(name) {
        return Err(format!(
            "{name} deletes data, so the built-in assistant can't run it. Ask the user to do it in Orca."
        ));
    }
    if assistant_refuses(name) {
        return Err(format!(
            "{name} clones a repo and runs its commands, so the built-in assistant can't run it. Ask the user to do it on the Workspace page."
        ));
    }
    crate::agent::execute_tool(state, name, args).await
}

/// Tools the built-in assistant, which runs without asking, doesn't get:
/// those that delete data, and those that fetch a repo and run what it
/// says (text in logs or pages it reads could steer it there).
pub(super) fn assistant_refuses(name: &str) -> bool {
    deletes_data(name) || matches!(name, "join_workspace" | "setup_project")
}

/// Tools that change things but only add or start: nothing is lost.
const MCP_ADDITIVE: &[&str] = &[
    "start_container",
    "restart_container",
    "stack_restart",
    "pull_image",
    "stack_pull",
    "create_network",
    "compose_up",
    "deploy_template",
    "gateway_start",
    "gateway_add_route",
    "add_project",
    "start_build",
    "instance_up",
    "k8s_restart_deployment",
    "setup_project",
    "offer_update",
    "fetch_project_secrets",
    "database_snapshot",
];

/// Everything else that changes state may stop, overwrite or delete
/// something, so clients should ask first.
fn mcp_destructive(name: &str) -> bool {
    !mcp_read_only(name) && !MCP_ADDITIVE.contains(&name)
}

/// Tools that delete data or work. The built-in assistant runs tools
/// without asking, so it doesn't get these; MCP clients ask first.
pub(crate) fn deletes_data(name: &str) -> bool {
    name.starts_with("remove_")
        || name.starts_with("prune_")
        || name.starts_with("k8s_delete")
        || matches!(
            name,
            "instance_down"
                | "instance_db_reset"
                | "database_reset"
                | "database_restore"
                | "database_import"
                | "compose_down"
                | "write_orca_yaml"
                | "gateway_remove_route"
        )
}

/// MCP (Model Context Protocol) JSON-RPC endpoint.
///
/// Handles:
/// - `initialize` — server info
/// - `tools/list` — tool catalog in MCP format
/// - `tools/call` — execute a tool
async fn agent_mcp(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> axum::response::Response {
    let jsonrpc = "2.0";
    let id = body.get("id").cloned();
    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");

    // Notifications (no id) get no JSON-RPC response: 202 Accepted.
    let Some(id) = id else {
        return StatusCode::ACCEPTED.into_response();
    };

    let reply = |result: serde_json::Value| {
        Json(serde_json::json!({ "jsonrpc": jsonrpc, "id": id, "result": result })).into_response()
    };

    match method {
        "initialize" => {
            let requested = body
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let version = MCP_VERSIONS
                .iter()
                .find(|v| **v == requested)
                .copied()
                .unwrap_or(MCP_VERSIONS[0]);
            reply(serde_json::json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "orca", "title": "Orca", "version": env!("CARGO_PKG_VERSION") },
                "instructions": MCP_INSTRUCTIONS,
            }))
        }

        "ping" => reply(serde_json::json!({})),

        "tools/list" => {
            let tools: Vec<serde_json::Value> = orca_core::agent_tools::tool_catalog()
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.parameters,
                        "annotations": {
                            "readOnlyHint": mcp_read_only(&t.name),
                            "destructiveHint": mcp_destructive(&t.name),
                        },
                    })
                })
                .collect();
            reply(serde_json::json!({ "tools": tools }))
        }

        "tools/call" => {
            let params = body.get("params").cloned().unwrap_or_default();
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or(serde_json::json!({}));
            // Secrets (container environments, passwords in URLs) stay on
            // this machine: the client sends what it gets to its model.
            match crate::agent::execute_tool(&state, tool_name, arguments).await {
                Ok(result) => reply(serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&crate::agent::redact_secrets(&result)).unwrap_or_default(),
                    }],
                    "isError": false,
                })),
                Err(err) => reply(serde_json::json!({
                    "content": [{ "type": "text", "text": crate::agent::redact_text(&err) }],
                    "isError": true,
                })),
            }
        }

        _ => Json(serde_json::json!({
            "jsonrpc": jsonrpc,
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        }))
        .into_response(),
    }
}

/// Generate a 16-byte random identifier, hex-encoded. Uses the OS RNG so
/// it doesn't collide between rapid calls (which nanosecond-based IDs
/// could).
fn uuid_v4() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}
