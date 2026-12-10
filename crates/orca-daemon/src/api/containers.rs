//! Containers: lifecycle, create and update, stats, exec and terminal, logs, files, commit and export.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{delete, get, post},
};
use futures::{SinkExt, StreamExt as FuturesStreamExt};
use orca_core::runtime::{ContainerRuntime, ContainerStats};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

use crate::state::AppState;

use super::volumes::VolumeFilesQuery;
use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Containers
        .route("/containers", get(list_containers).post(create_container))
        .route("/containers/{id}", get(inspect_container))
        .route("/containers/{id}/start", post(start_container))
        .route("/containers/{id}/stop", post(stop_container))
        .route("/containers/{id}/kill", post(kill_container))
        .route("/containers/{id}", delete(remove_container))
        .route("/containers/stats", get(all_container_stats))
        .route("/containers/{id}/stats", get(container_stats))
        .route("/containers/{id}/logs", get(container_logs_sse))
        .route("/containers/{id}/update", post(update_container))
        .route("/containers/{id}/exec", post(exec_container))
        .route("/containers/{id}/terminal", get(container_terminal_ws))
        .route("/containers/{id}/export/run", get(export_docker_run))
        .route("/containers/{id}/export/compose", get(export_compose))
        .route("/containers/{id}/files", get(container_list_files))
        .route("/containers/{id}/file", get(container_read_file))
        .route("/containers/{id}/rename", post(rename_container))
        .route("/containers/{id}/probe-ports", post(probe_container_ports))
        .route("/containers/{id}/commit", post(commit_container))
        .route("/containers/{id}/export/tar", get(export_container_tar))
}

// --- Containers ---

async fn list_containers(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let containers = state.rt().await.list_containers(true).await?;
    Ok(Json(containers))
}

async fn inspect_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let container = state.rt().await.inspect_container(&id).await?;
    Ok(Json(container))
}

async fn start_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    state.rt().await.start_container(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn stop_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    state.rt().await.stop_container(&id, 10).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn kill_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    state.rt().await.kill_container(&id, "SIGKILL").await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let rt = state.rt().await;
    rt.remove_container(&id, false).await?;
    rt.forget_disk();
    Ok(StatusCode::NO_CONTENT)
}

async fn rename_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, ApiError> {
    let name = body["name"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing 'name' field"))?;
    state.rt().await.rename_container(&id, name).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// What the container's published ports speak: connects to each one, so
/// only on request.
async fn probe_container_ports(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let rt = state.rt().await;
    let containers = rt.list_containers(true).await?;
    let container = containers
        .iter()
        .find(|c| c.id == id || c.name == id)
        .ok_or_else(|| anyhow::anyhow!("No container named {id}"))?;
    Ok(Json(
        crate::port_probe::probe(rt.host.as_deref(), &container.ports).await,
    ))
}

// --- Container Update (resource limits) ---

#[derive(Deserialize)]
struct UpdateContainerRequest {
    /// Memory limit as human-readable string (e.g. "512m", "1g") or raw bytes, or null to clear.
    #[serde(default)]
    memory_limit: Option<String>,
    /// CPU cores limit (e.g. 0.5, 2.0), or null to clear.
    #[serde(default)]
    cpu_limit: Option<f64>,
    /// Restart policy: "no", "always", "unless-stopped", "on-failure".
    #[serde(default)]
    restart_policy: Option<String>,
}

async fn update_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<UpdateContainerRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use orca_core::runtime::ContainerUpdateOpts;

    let memory_limit = body.memory_limit.as_deref().map(parse_memory_string).transpose()?;

    // If memory limit is set but no swap specified, set swap to 2x memory
    // (Docker default behavior when --memory-swap is not explicitly set)
    let memory_swap = memory_limit.map(|m| (m * 2) as i64);

    let opts = ContainerUpdateOpts {
        memory_limit,
        memory_swap,
        cpu_limit: body.cpu_limit,
        restart_policy: body.restart_policy,
    };

    state.rt().await.update_container(&id, opts).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

// --- Container Create ---

#[derive(Deserialize)]
struct CreateContainerRequest {
    image: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default)]
    env: std::collections::HashMap<String, String>,
    #[serde(default)]
    ports: Vec<orca_core::runtime::PortMapping>,
    #[serde(default)]
    volumes: Vec<orca_core::runtime::VolumeMount>,
    #[serde(default)]
    labels: std::collections::HashMap<String, String>,
    #[serde(default)]
    restart_policy: Option<String>,
    #[serde(default)]
    network: Option<String>,
    /// CPU cores limit (e.g. 0.5, 2.0).
    #[serde(default)]
    cpu_limit: Option<f64>,
    /// Memory limit as a human-readable string (e.g. "512m", "1g") or raw bytes.
    #[serde(default)]
    memory_limit: Option<String>,
    /// Run as specific user (e.g., "1000:1000"). Maps to Docker's --user flag.
    #[serde(default)]
    user: Option<String>,
    /// Give the container the host's NVIDIA GPUs (`--gpus all`).
    #[serde(default)]
    gpu: bool,
}

/// Parse a human-readable memory string (e.g. "512m", "1g", "256k") into bytes.
fn parse_memory_string(s: &str) -> anyhow::Result<u64> {
    let s = s.trim().to_lowercase();
    if s.is_empty() {
        anyhow::bail!("empty memory string");
    }

    // Try parsing as raw bytes first
    if let Ok(bytes) = s.parse::<u64>() {
        return Ok(bytes);
    }

    let (num_str, multiplier) = if let Some(n) = s.strip_suffix("gi") {
        (n, 1024u64 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix("mi") {
        (n, 1024u64 * 1024)
    } else if let Some(n) = s.strip_suffix("ki") {
        (n, 1024u64)
    } else if let Some(n) = s.strip_suffix('g') {
        (n, 1_000_000_000u64)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 1_000_000u64)
    } else if let Some(n) = s.strip_suffix('k') {
        (n, 1_000u64)
    } else if let Some(n) = s.strip_suffix('b') {
        (n, 1u64)
    } else {
        anyhow::bail!("invalid memory format: '{s}' (use e.g. 512m, 1g, 256k)");
    };

    let num: f64 = num_str
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid number in memory string: '{s}'"))?;
    Ok((num * multiplier as f64) as u64)
}

async fn create_container(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateContainerRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use orca_core::runtime::ContainerCreateOpts;

    let memory_limit = body.memory_limit.as_deref().map(parse_memory_string).transpose()?;

    let opts = ContainerCreateOpts {
        image: body.image,
        name: body.name,
        command: body.command,
        env: body.env,
        ports: body.ports,
        volumes: body.volumes,
        labels: body.labels,
        restart_policy: body.restart_policy,
        network: body.network,
        detach: true,
        entrypoint: None,
        remove_on_exit: false,
        cpu_limit: body.cpu_limit,
        memory_limit,
        memory_swap: None,
        gpu: body.gpu,
        user: body.user,
        extra_hosts: vec![],
    };

    let id = state.rt().await.create_container(opts).await?;

    Ok((StatusCode::CREATED, Json(serde_json::json!({ "id": id }))))
}

/// Stats of all running containers, for views that show many at once.
async fn all_container_stats(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(state.rt().await.all_container_stats().await?))
}

async fn container_stats(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<ContainerStats>, ApiError> {
    let stats = state.rt().await.container_stats(&id).await?;
    Ok(Json(stats))
}

// --- Container Exec ---

#[derive(Deserialize)]
struct ExecRequest {
    command: Vec<String>,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    env: Option<std::collections::HashMap<String, String>>,
}

async fn exec_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<ExecRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use orca_core::runtime::ExecOpts;

    let opts = ExecOpts {
        container: id,
        command: body.command,
        interactive: false,
        tty: false,
        env: body.env.unwrap_or_default(),
        workdir: body.workdir,
    };

    let result = state.rt().await.exec(opts).await?;
    Ok(Json(result))
}

// --- Interactive Terminal WebSocket ---

async fn container_terminal_ws(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, StatusCode> {
    // WebSocket upgrades bypass the auth middleware (GET that upgrades),
    // so we check the token from a query parameter instead. Treat an
    // empty configured token as "never authenticated" so a future bug in
    // `ensure_token` can't open this endpoint up.
    let token = params.get("token").map(|s| s.as_str()).unwrap_or("");
    use subtle::ConstantTimeEq;
    if state.api_token.is_empty()
        || state.api_token.len() != token.len()
        || state.api_token.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() != 1
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(ws.on_upgrade(move |socket| handle_terminal(socket, state, id)))
}

async fn handle_terminal(socket: WebSocket, state: Arc<AppState>, container_id: String) {
    use bollard::exec::{CreateExecOptions, ResizeExecOptions, StartExecOptions, StartExecResults};

    // Create exec with TTY
    let exec = match state
        .rt()
        .await
        .docker
        .create_exec(
            &container_id,
            CreateExecOptions {
                cmd: Some(vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "if command -v bash > /dev/null 2>&1; then exec bash; else exec sh; fi".to_string(),
                ]),
                attach_stdin: Some(true),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                tty: Some(true),
                env: Some(vec![
                    "TERM=xterm-256color".to_string(),
                    "COLORTERM=truecolor".to_string(),
                ]),
                ..Default::default()
            },
        )
        .await
    {
        Ok(e) => e,
        Err(e) => {
            let (mut ws_sender, _) = socket.split();
            let _ = ws_sender
                .send(Message::Text(format!("\r\nFailed to create exec: {e}\r\n").into()))
                .await;
            return;
        }
    };

    let exec_id = exec.id.clone();

    // Start exec with TTY attached
    let start_opts = Some(StartExecOptions {
        detach: false,
        tty: true,
        ..Default::default()
    });

    match state.rt().await.docker.start_exec(&exec_id, start_opts).await {
        Ok(StartExecResults::Attached { mut output, mut input }) => {
            let (mut ws_sender, mut ws_receiver) = socket.split();

            // Container stdout/stderr -> WebSocket
            let output_task = tokio::spawn(async move {
                use futures::stream::StreamExt;
                while let Some(Ok(log_output)) = output.next().await {
                    let bytes = log_output.into_bytes();
                    if ws_sender.send(Message::Binary(bytes.to_vec().into())).await.is_err() {
                        break;
                    }
                }
            });

            // WebSocket input -> Container stdin (+ resize handling)
            let exec_id_for_input = exec.id.clone();
            let docker = state.rt().await.docker.clone();
            let input_task = tokio::spawn(async move {
                while let Some(Ok(msg)) = ws_receiver.next().await {
                    match msg {
                        Message::Text(text) => {
                            // Check for resize message (JSON with cols/rows)
                            if let Ok(resize) = serde_json::from_str::<serde_json::Value>(&text)
                                && let (Some(cols), Some(rows)) = (
                                    resize.get("cols").and_then(|c| c.as_u64()),
                                    resize.get("rows").and_then(|r| r.as_u64()),
                                )
                            {
                                let _ = docker
                                    .resize_exec(
                                        &exec_id_for_input,
                                        ResizeExecOptions {
                                            width: cols as u16,
                                            height: rows as u16,
                                        },
                                    )
                                    .await;
                                continue;
                            }
                            if input.write_all(text.as_bytes()).await.is_err() {
                                break;
                            }
                        }
                        Message::Binary(data) => {
                            if input.write_all(&data).await.is_err() {
                                break;
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            });

            // Wait for either task to complete
            tokio::select! {
                _ = output_task => {}
                _ = input_task => {}
            }
        }
        Ok(StartExecResults::Detached) => {
            let (mut ws_sender, _) = socket.split();
            let _ = ws_sender
                .send(Message::Text("\r\nExec started in detached mode\r\n".into()))
                .await;
        }
        Err(e) => {
            let (mut ws_sender, _) = socket.split();
            let _ = ws_sender
                .send(Message::Text(format!("\r\nFailed to start exec: {e}\r\n").into()))
                .await;
        }
    }
}

// --- Container Export ---

async fn export_docker_run(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let container = state.rt().await.inspect_container(&id).await?;
    let cmd = orca_backend_common::export::container_to_docker_run(&container);
    Ok(Json(serde_json::json!({ "command": cmd })))
}

async fn export_compose(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let container = state.rt().await.inspect_container(&id).await?;
    let project_name = container.name.replace('/', "").replace('-', "_");
    let yaml = orca_backend_common::export::containers_to_compose(&[container], &project_name);
    Ok(Json(serde_json::json!({ "yaml": yaml })))
}

// --- Container Logs (SSE) ---

#[derive(Deserialize)]
struct LogsQuery {
    tail: Option<u32>,
    follow: Option<bool>,
}

async fn container_logs_sse(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let follow = query.follow.unwrap_or(true);
    let tail = query.tail.or(Some(200));

    let mut rx = state.rt().await.container_logs(&id, follow, tail).await?;

    let stream = async_stream::stream! {
        while let Some(line) = rx.recv().await {
            yield Ok(SseEvent::default().data(line));
        }
    };

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive")))
}

// --- Container File Browsing ---

async fn container_list_files(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<VolumeFilesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let subpath = query.path.unwrap_or_default();
    let sanitized: String = subpath
        .split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .collect::<Vec<_>>()
        .join("/");
    let browse_path = if sanitized.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", sanitized)
    };

    let lines = run_in_container(&state.rt().await.docker, &id, vec!["ls", "-la", &browse_path]).await?;

    let mut entries = Vec::new();
    for line in &lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("total") {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 9 {
            let permissions = parts[0];
            let is_dir = permissions.starts_with('d');
            let size_str = parts[4];
            let modified = format!("{} {} {}", parts[5], parts[6], parts[7]);
            let name_part = parts[8..].join(" ");
            if name_part == "." || name_part == ".." {
                continue;
            }
            let display_name = if let Some(arrow) = name_part.find(" -> ") {
                &name_part[..arrow]
            } else {
                &name_part
            };
            let is_link = permissions.starts_with('l');
            entries.push(serde_json::json!({
                "name": display_name,
                "size": size_str,
                "permissions": permissions,
                "modified": &modified,
                "is_dir": is_dir || is_link,
                "link_target": if is_link { name_part.find(" -> ").map(|i| &name_part[i+4..]) } else { None },
            }));
        }
    }

    Ok(Json(serde_json::json!({ "entries": entries, "path": sanitized })))
}

async fn container_read_file(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<VolumeFilesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let file_path = query.path.unwrap_or_default();
    let sanitized: String = file_path
        .split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .collect::<Vec<_>>()
        .join("/");
    let full_path = format!("/{}", sanitized);

    let lines = run_in_container(&state.rt().await.docker, &id, vec!["cat", &full_path]).await?;

    Ok(Json(serde_json::json!({ "content": lines.join("\n") })))
}

/// Run a command inside a running container using docker exec,
/// collecting stdout and returning lines.
async fn run_in_container(docker: &bollard::Docker, container_id: &str, cmd: Vec<&str>) -> anyhow::Result<Vec<String>> {
    use bollard::exec::{CreateExecOptions, StartExecResults};
    use futures::StreamExt;

    let exec = docker
        .create_exec(
            container_id,
            CreateExecOptions {
                cmd: Some(cmd.iter().map(|s| s.to_string()).collect()),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create exec: {e}"))?;

    let output = docker
        .start_exec(&exec.id, None)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to start exec: {e}"))?;

    let mut stdout_lines = Vec::new();
    let mut stderr_lines = Vec::new();

    if let StartExecResults::Attached { mut output, .. } = output {
        while let Some(Ok(msg)) = output.next().await {
            let is_stderr = matches!(msg, bollard::container::LogOutput::StdErr { .. });
            let text = msg.to_string();
            for line in text.lines() {
                if !line.is_empty() {
                    if is_stderr {
                        stderr_lines.push(line.to_string());
                    } else {
                        stdout_lines.push(line.to_string());
                    }
                }
            }
        }
    }

    // Check exit code
    let inspect = docker
        .inspect_exec(&exec.id)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to inspect exec: {e}"))?;

    if let Some(code) = inspect.exit_code
        && code != 0
    {
        let stderr = stderr_lines.join("\n");
        let msg = if stderr.is_empty() {
            format!("Command failed with exit code {code}")
        } else {
            format!("Command failed with exit code {code}: {stderr}")
        };
        return Err(anyhow::anyhow!("{msg}"));
    }

    Ok(stdout_lines)
}

// --- Container Commit ---

#[derive(Deserialize)]
struct CommitRequest {
    repo: String,
    #[serde(default)]
    tag: Option<String>,
}

async fn commit_container(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<CommitRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use bollard::container::Config;
    use bollard::image::CommitContainerOptions;

    let tag_value = body.tag.unwrap_or_else(|| "latest".into());
    let options = CommitContainerOptions {
        container: id.clone(),
        repo: body.repo.clone(),
        tag: tag_value.clone(),
        comment: String::new(),
        author: String::new(),
        pause: true,
        changes: None,
    };
    let config = Config::<String> { ..Default::default() };
    let result = state
        .rt()
        .await
        .docker
        .commit_container(options, config)
        .await
        .map_err(|e| anyhow::anyhow!("Commit failed: {e}"))?;

    Ok(Json(serde_json::json!({ "id": result.id.unwrap_or_default() })))
}

// --- Image Import ---

// --- Container Export (tar) ---

#[derive(Deserialize)]
struct ExportContainerQuery {
    path: String,
}

async fn export_container_tar(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<ExportContainerQuery>,
) -> Result<impl IntoResponse, ApiError> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    let dest = validate_user_file_path(&query.path, true)?;
    let docker = &state.rt().await.docker;
    let mut stream = docker.export_container(&id);
    // Open with create_new to avoid following symlinks and clobbering
    // unrelated files.
    let std_file = {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&dest)
            .map_err(|e| anyhow::anyhow!("Failed to create file: {e}"))?
    };
    let mut file = tokio::fs::File::from_std(std_file);

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| anyhow::anyhow!("Export stream error: {e}"))?;
        file.write_all(&bytes)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to write file: {e}"))?;
    }
    file.flush()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to flush file: {e}"))?;

    Ok(Json(serde_json::json!({ "ok": true })))
}
