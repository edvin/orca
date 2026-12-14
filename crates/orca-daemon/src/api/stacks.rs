//! Compose stacks: start, stop, up and down, deploys from a folder, orca.yaml hooks, gateway routes and links, and the stack's env file.

use orca_backend_common::wsl::OnEngine;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, patch, post},
};
use orca_core::compose::{self, ComposeRunner};
use orca_core::runtime::ContainerRuntime;

use crate::state::AppState;

use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Stacks (compose projects)
        .route("/stacks", get(list_stacks))
        .route("/stacks/{name}", get(get_stack))
        .route("/stacks/{name}/start", post(start_stack))
        .route("/stacks/{name}/stop", post(stop_stack))
        .route("/stacks/{name}/restart", post(restart_stack))
        .route("/stacks/{name}/up", post(compose_up))
        .route(
            "/stacks/{name}/compose-files",
            get(crate::stack_files::get).put(crate::stack_files::save),
        )
        .route(
            "/stacks/{name}/profiles",
            get(crate::stack_profiles::get).put(crate::stack_profiles::set),
        )
        .route(
            "/stacks/{name}/orca-yaml",
            get(crate::stack_yaml::get).put(crate::stack_yaml::save),
        )
        .route("/orca-yaml/validate", post(crate::stack_yaml::validate))
        .route("/stacks/{name}/down", post(compose_down))
        .route("/stacks/deploy", post(compose_deploy_path))
        .route("/folders/inspect", post(crate::folders::inspect))
        .route("/folders/compose", post(crate::folders::create_compose))
        .route("/folders/env", post(crate::folders::set_env))
        .route("/stacks/validate", post(validate_compose))
        .route("/stacks/{name}/pull", post(compose_pull))
        .route("/stacks/{name}/env", patch(update_stack_env))
        .route("/stacks/{name}/dir", get(get_stack_dir))
}

// --- Stacks (Compose Projects) ---

pub(super) async fn get_stacks(state: &AppState) -> Result<Vec<compose::ComposeProject>, ApiError> {
    let containers = state.rt().await.list_containers(true).await?;
    Ok(compose::extract_projects(&containers))
}

async fn list_stacks(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let stacks = get_stacks(&state).await?;
    Ok(Json(stacks))
}

async fn get_stack(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let stacks = get_stacks(&state).await?;
    let stack = stacks
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("Stack '{name}' not found"))?;
    Ok(Json(stack))
}

/// 204 when every service did what was asked; otherwise an error naming
/// the services that failed and why. (A 207 with the errors in its body
/// read as success to every client.)
fn services_done(what: &str, errors: Vec<String>) -> Result<axum::response::Response, ApiError> {
    if errors.is_empty() {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ApiError(anyhow::anyhow!("{what} failed:\n{}", errors.join("\n"))))
    }
}

async fn start_stack(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let stacks = get_stacks(&state).await?;
    let stack = stacks
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("Stack '{name}' not found"))?;
    // A workspace project with a `start:` command starts through it.
    if let Some(r) = crate::workspace::start_by_command(&state, stack, false).await {
        return r.map(|()| StatusCode::NO_CONTENT.into_response());
    }

    let mut errors = Vec::new();
    for service in &stack.services {
        if service.state != orca_core::runtime::ContainerState::Running
            && let Err(e) = state.rt().await.start_container(&service.container_id).await
        {
            errors.push(format!("{}: {e}", service.name));
        }
    }

    services_done(&format!("Starting {name}"), errors)
}

async fn stop_stack(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let stacks = get_stacks(&state).await?;
    let stack = stacks
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("Stack '{name}' not found"))?;

    let mut errors = Vec::new();
    for service in &stack.services {
        if service.state == orca_core::runtime::ContainerState::Running
            && let Err(e) = state.rt().await.stop_container(&service.container_id, 10).await
        {
            errors.push(format!("{}: {e}", service.name));
        }
    }

    services_done(&format!("Stopping {name}"), errors)
}

async fn restart_stack(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let stacks = get_stacks(&state).await?;
    let stack = stacks
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("Stack '{name}' not found"))?;
    // A workspace project with a `start:` command: stopped, then started through it.
    if let Some(r) = crate::workspace::start_by_command(&state, stack, true).await {
        return r.map(|()| StatusCode::NO_CONTENT.into_response());
    }

    let mut errors = Vec::new();
    // Stop all running
    for service in &stack.services {
        if service.state == orca_core::runtime::ContainerState::Running
            && let Err(e) = state.rt().await.stop_container(&service.container_id, 10).await
        {
            errors.push(format!("stop {}: {e}", service.name));
        }
    }
    // Start all
    for service in &stack.services {
        if let Err(e) = state.rt().await.start_container(&service.container_id).await {
            errors.push(format!("start {}: {e}", service.name));
        }
    }

    services_done(&format!("Restarting {name}"), errors)
}

// --- Compose CLI operations ---

/// Resolve a stack by name and return its working_dir + config_file.
pub(crate) async fn resolve_stack_dir(state: &AppState, name: &str) -> Result<(String, Option<String>), ApiError> {
    let stacks = get_stacks(state).await?;
    let stack = stacks
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("Stack '{name}' not found"))?;

    let working_dir = stack
        .working_dir
        .ok_or_else(|| anyhow::anyhow!("Stack '{name}' has no working directory"))?;

    Ok((working_dir, stack.config_file))
}

/// `Ok` when a compose command succeeded; otherwise "{what} failed:" and
/// the last 20 lines of its stderr (where Compose puts the reason), else of
/// its stdout, else its exit code.
pub(crate) fn compose_check(what: &str, output: &orca_core::compose::ComposeOutput) -> Result<(), String> {
    if output.success {
        return Ok(());
    }
    let text = if output.stderr.trim().is_empty() {
        &output.stdout
    } else {
        &output.stderr
    };
    let tail: Vec<&str> = text.trim_end().lines().rev().take(20).collect();
    let detail = if tail.is_empty() {
        format!("exit code {}", output.exit_code)
    } else {
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    };
    Err(format!("{what} failed:\n{detail}"))
}

/// [`compose_check`] as a 400, so every client (GUI, CLI, agents) sees a
/// failed compose command as a failure, with Compose's reason.
pub(crate) fn compose_ok(what: &str, output: &orca_core::compose::ComposeOutput) -> Result<(), ApiError> {
    compose_check(what, output).map_err(ApiError::bad_request)
}

async fn compose_up(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let (dir, config) = resolve_stack_dir(&state, &name).await?;
    let output = crate::stack_profiles::up(&state, &name, &dir, config.as_deref()).await?;
    compose_ok(&format!("Starting {name}"), &output)?;
    let hooks = run_stack_hooks(&state, &dir, config.as_deref()).await;
    let mut body = serde_json::to_value(&output).map_err(anyhow::Error::from)?;
    body["hooks"] = serde_json::json!(hooks);
    Ok(Json(body))
}

/// Deploy a compose stack from a directory path (for new stacks not yet running).
async fn compose_deploy_path(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, ApiError> {
    let dir = body
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'path' field"))?;
    // A project folder (with a compose file Compose finds by itself), or a
    // compose file in one, as `docker compose` itself would take them.
    let (validated, compose_file) = deploy_target(dir).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let validated_str = validated.to_string_lossy().to_string();
    // The compose project is named as compose names it (the file's `name:`,
    // else the folder's); its remembered profiles apply.
    let project = crate::folders::stack_name(&state, &validated)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let output = crate::stack_profiles::up(&state, &project, &validated_str, compose_file.as_deref()).await?;
    compose_ok(&format!("Starting {project}"), &output)?;

    // The stack's orca.yaml routes and links are applied by the gateway
    // sync, as for any compose project; show which hostnames it asks for.
    let domain = state.config.lock().await.gateway.domain.clone();
    let registered_routes: Vec<serde_json::Value> = parse_orca_yaml_gateway_routes(validated.as_path())
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "hostname": crate::project_config::qualify_hostname(&r.hostname, &domain),
                "service": r.service,
                "port": r.port,
                "path": r.path,
            })
        })
        .collect();
    crate::gateway_sync::routes_changed();

    let hooks = run_stack_hooks(&state, &validated_str, compose_file.as_deref()).await;

    Ok(Json(serde_json::json!({
        "name": project,
        "stdout": output.stdout,
        "stderr": output.stderr,
        "exit_code": output.exit_code,
        "gateway_routes": registered_routes,
        "hooks": hooks,
    })))
}

/// Start the compose project in a folder, as Open folder and `orca deploy`
/// do: its compose files (orca.yaml's list first), remembered profiles, and
/// its setup hooks. Returns the stack's name.
pub(crate) async fn deploy_folder(state: &AppState, dir: &std::path::Path) -> anyhow::Result<String> {
    let (validated, compose_file) = deploy_target(&dir.to_string_lossy())?;
    let validated_str = validated.to_string_lossy().to_string();
    let project = crate::folders::stack_name(state, &validated).await?;
    let output = crate::stack_profiles::up(state, &project, &validated_str, compose_file.as_deref()).await?;
    crate::gateway_sync::routes_changed();
    if !output.success {
        let tail: Vec<&str> = output.stderr.lines().rev().take(12).collect();
        anyhow::bail!(
            "compose up failed:\n{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    for h in run_stack_hooks(state, &validated_str, compose_file.as_deref()).await {
        if h.get("success").and_then(|v| v.as_bool()) == Some(false) {
            anyhow::bail!(
                "setup hook '{}' failed: {}",
                h.get("hook").and_then(|v| v.as_str()).unwrap_or("?"),
                h.get("output").and_then(|v| v.as_str()).unwrap_or("").trim()
            );
        }
    }
    Ok(project)
}

/// Validate a compose file by running `docker compose -f <path> config`.
async fn validate_compose(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, ApiError> {
    let path = body
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'path' field"))?;
    let validated =
        validate_compose_path(path).map_err(|e| ApiError::bad_request(format!("invalid compose path: {e}")))?;
    let validated_str = validated.to_string_lossy().to_string();

    let rt = state.rt().await;
    let runtime = rt.detect_runtime().await;

    let (program, base_args): (&str, Vec<&str>) = match runtime {
        orca_core::runtime::RuntimeKind::Podman => ("podman", vec!["compose"]),
        orca_core::runtime::RuntimeKind::Docker => ("docker", vec!["compose"]),
    };

    let mut cmd = tokio::process::Command::new(program);
    for arg in &base_args {
        cmd.arg(arg);
    }
    cmd.arg("-f").arg(&validated_str).arg("config").arg("-q");
    let mut cmd = cmd.on_engine();
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let output = cmd
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to run compose config: {e}"))?;

    if output.status.success() {
        Ok(Json(serde_json::json!({ "valid": true })))
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        Ok(Json(serde_json::json!({ "valid": false, "error": stderr })))
    }
}

async fn compose_down(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let (dir, config) = resolve_stack_dir(&state, &name).await?;
    let rt = state.rt().await;
    let output = rt.compose_down(&dir, config.as_deref()).await?;
    rt.forget_disk();
    compose_ok(&format!("Removing {name}"), &output)?;
    Ok(Json(output))
}

async fn compose_pull(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let (dir, config) = resolve_stack_dir(&state, &name).await?;
    let output = state.rt().await.compose_pull(&dir, config.as_deref()).await?;
    compose_ok(&format!("Pulling images for {name}"), &output)?;
    Ok(Json(output))
}

/// Base directory for compose stacks deployed from templates.
pub(super) fn stacks_base_dir() -> std::path::PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("orca")
        .join("stacks")
}

/// Validate that a caller-supplied stack path resolves inside
/// `stacks_base_dir()`. Rejects `..` sequences and any path whose
/// canonical form escapes the stacks root. Used to guard endpoints that
/// pass `path` straight to `docker compose -f <path>`; without this,
/// an authenticated API caller could invoke compose against arbitrary
/// compose files anywhere the daemon user can read.
/// File names `docker compose` looks for in a folder, in its order.
pub(crate) const COMPOSE_FILE_NAMES: &[&str] = &[
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

/// What `orca deploy <path>` runs: the project folder, and the compose
/// files when they aren't the ones Compose finds by itself: a file the path
/// names, or the `compose:` list in the folder's orca.yaml (comma-joined,
/// as the stack's config files are).
fn deploy_target(p: &str) -> anyhow::Result<(std::path::PathBuf, Option<String>)> {
    let path = std::path::Path::new(p);
    if !path.is_absolute() {
        anyhow::bail!("'{p}' is not an absolute path");
    }
    let path = path
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("'{p}' can't be read: {e}"))?;
    if path.is_file() {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext != "yml" && ext != "yaml" {
            anyhow::bail!("'{p}' is not a compose file (.yml or .yaml)");
        }
        let dir = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("'{p}' has no folder"))?
            .to_path_buf();
        return Ok((dir, Some(path.to_string_lossy().to_string())));
    }
    if let Some(files) = orca_yaml_compose_files(&path)? {
        return Ok((path, Some(files.join(","))));
    }
    if !COMPOSE_FILE_NAMES.iter().any(|f| path.join(f).is_file()) {
        anyhow::bail!("'{p}' has no compose file ({})", COMPOSE_FILE_NAMES.join(", "));
    }
    Ok((path, None))
}

/// The compose files a folder's orca.yaml lists under `compose:`, if any.
pub(crate) fn orca_yaml_compose_files(dir: &std::path::Path) -> anyhow::Result<Option<Vec<String>>> {
    let Some(list) = orca_core::dev::schema::OrcaYaml::load(dir)
        .ok()
        .and_then(|y| y.compose.map(|c| c.to_vec()))
        .filter(|l| !l.is_empty())
    else {
        return Ok(None);
    };
    let files = crate::dev::ops::compose_files(dir, Some(list))?;
    Ok(Some(files.iter().map(|f| f.to_string_lossy().to_string()).collect()))
}

fn validate_compose_path(p: &str) -> anyhow::Result<std::path::PathBuf> {
    if p.is_empty() {
        anyhow::bail!("path must not be empty");
    }
    let base = stacks_base_dir().canonicalize().unwrap_or_else(|_| stacks_base_dir());
    let raw = std::path::PathBuf::from(p);
    // Reject explicit traversal components up-front so we give a clear
    // error even when the parent path doesn't exist yet.
    if raw.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        anyhow::bail!("path must not contain '..'");
    }
    // Canonicalize so that symlink traversal can't sneak outside the
    // stacks directory.
    let canonical = raw
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("cannot canonicalize compose path: {e}"))?;
    if !canonical.starts_with(&base) {
        anyhow::bail!("path must resolve inside the Orca stacks directory");
    }
    Ok(canonical)
}

/// Hooks from a stack's orca.yaml, run after every `up`:
/// ```yaml
/// hooks:
///   after_up:
///     - "temporal: temporal operator search-attribute create --name tenant --type Keyword"
/// ```
/// Each is `"service: command"`, run with `sh -c` in that service, so make
/// them safe to repeat.
fn parse_orca_yaml_hooks(dir: &std::path::Path) -> Vec<String> {
    orca_core::dev::OrcaYaml::load(dir)
        .map(|y| y.hooks.after_up)
        .unwrap_or_default()
}

/// Run a stack's `after_up` hooks in order. A failing hook is reported and
/// the rest still run: the stack itself is up.
pub(crate) async fn run_stack_hooks(state: &AppState, dir: &str, config: Option<&str>) -> Vec<serde_json::Value> {
    run_stack_hooks_from(state, std::path::Path::new(dir), dir, config, None).await
}

/// As [`run_stack_hooks`], with the orca.yaml in `yaml_dir`. With `project`,
/// the stack's containers are those of that compose project, wherever they
/// were created from (a workspace taking over another folder's containers).
pub(crate) async fn run_stack_hooks_from(
    state: &AppState,
    yaml_dir: &std::path::Path,
    dir: &str,
    config: Option<&str>,
    project: Option<&str>,
) -> Vec<serde_json::Value> {
    let hooks = parse_orca_yaml_hooks(yaml_dir);
    let rt = state.rt().await;
    // Services that run: a hook for one whose profile is off is skipped.
    let running: Vec<String> = rt
        .list_containers(false)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|c| match project {
            Some(p) => c.labels.get("com.docker.compose.project").map(String::as_str) == Some(p),
            None => {
                c.labels
                    .get("com.docker.compose.project.working_dir")
                    .map(String::as_str)
                    == Some(dir)
            }
        })
        .filter_map(|c| c.labels.get("com.docker.compose.service").cloned())
        .collect();
    let mut results = Vec::new();
    for hook in hooks {
        let result = match orca_core::dev::schema::parse_hook(&hook) {
            Ok((service, _)) if !running.contains(&service) => {
                results.push(serde_json::json!({
                    "hook": hook,
                    "success": true,
                    "skipped": true,
                    "output": format!("Skipped: '{service}' isn't running."),
                }));
                continue;
            }
            Ok((service, command)) => rt.compose_exec(dir, config, &service, &command).await,
            Err(e) => Err(e),
        };
        let (success, output) = match result {
            Ok(out) => (out.success, format!("{}{}", out.stdout, out.stderr)),
            Err(e) => (false, format!("{e:#}")),
        };
        if !success {
            tracing::warn!("stack hook '{hook}' failed: {}", output.lines().last().unwrap_or(""));
        }
        // Keep the end of the output: that's where errors are.
        let tail: String = output
            .chars()
            .rev()
            .take(4000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        results.push(serde_json::json!({ "hook": hook, "success": success, "output": tail }));
    }
    results
}

/// Parse gateway routes from an orca.yaml file in the given directory.
/// Expected format:
/// ```yaml
/// gateway:
///   - hostname: app
///     service: frontend
///     port: 3000
/// ```
pub(super) fn parse_orca_yaml_gateway_routes(
    dir: &std::path::Path,
) -> Option<Vec<orca_core::templates::GatewayRouteTemplate>> {
    let routes = orca_core::dev::OrcaYaml::load(dir).ok()?.gateway;
    if routes.is_empty() { None } else { Some(routes) }
}

/// Parse environment links from an orca.yaml file in the given directory.
/// Expected format:
/// ```yaml
/// links:
///   Storefront:
///     - name: Web App
///       local: storefront
///       staging: https://staging.example.com
///   Admin:
///     - name: Admin Panel
///       local: admin
///       production: https://admin.example.com
/// ```
pub(super) fn parse_orca_yaml_links(dir: &std::path::Path) -> Option<Vec<orca_core::config::StackLinkGroup>> {
    let stack_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();
    let groups: Vec<_> = orca_core::dev::OrcaYaml::load(dir)
        .ok()?
        .links
        .into_iter()
        .map(|g| orca_core::config::StackLinkGroup {
            stack: stack_name.clone(),
            group: g.group,
            links: g
                .links
                .into_iter()
                .map(|l| orca_core::config::EnvironmentLink {
                    name: l.name,
                    urls: l.urls,
                })
                .collect(),
        })
        .collect();
    if groups.is_empty() { None } else { Some(groups) }
}

/// Auto-register gateway routes after a compose stack deploy.
/// Returns the list of newly registered routes.
pub(super) async fn auto_register_gateway_routes(
    state: &Arc<AppState>,
    stack_name: &str,
    routes: &[orca_core::templates::GatewayRouteTemplate],
) -> Vec<orca_core::config::GatewayRoute> {
    let mut registered = Vec::new();
    {
        let mut config = state.config.lock().await;
        let domain = config.gateway.domain.clone();
        for route in routes {
            let container_name = format!("{}-{}-1", stack_name, route.service);
            let owner = format!("stack:{stack_name}");
            // `webmail` means webmail.<domain>: the browser never asks for a bare name.
            let hostname = crate::project_config::qualify_hostname(&route.hostname, &domain);
            let gw_route = orca_core::config::GatewayRoute {
                hostname: hostname.clone(),
                container_name: container_name.clone(),
                port: route.port,
                enabled: true,
                path: route.path.clone(),
                owner: Some(owner.clone()),
                sleeping: false,
                websocket: false,
                presentation: route.presentation.clone(),
            };
            // Redeploying the same stack refreshes its own routes; a route
            // owned by anything else keeps the hostname, and we say so
            // instead of silently leaving this stack unreachable.
            match config
                .gateway
                .routes
                .iter()
                .position(|r| r.hostname == hostname && r.path == route.path)
            {
                Some(i) if config.gateway.routes[i].owner.as_deref() == Some(owner.as_str()) => {
                    config.gateway.routes[i] = gw_route.clone();
                    registered.push(gw_route);
                }
                Some(i) => {
                    tracing::warn!(
                        "orca.yaml route {} for stack '{stack_name}' not registered: hostname already routed to {}",
                        hostname,
                        config.gateway.routes[i].container_name
                    );
                }
                None => {
                    config.gateway.routes.push(gw_route.clone());
                    registered.push(gw_route);
                }
            }
        }
        if !registered.is_empty()
            && let Err(e) = config.save()
        {
            tracing::warn!("Failed to save config after registering gateway routes: {e}");
        }
    }
    // Apply to running gateway
    if !registered.is_empty() && crate::gateway::is_running(state).await.unwrap_or(false) {
        let config = state.config.lock().await;
        let gw_config = config.gateway.clone();
        drop(config);
        let _ = crate::gateway::apply_config(state, &gw_config).await;
        for route in &registered {
            let _ = crate::gateway::ensure_network_connectivity(state, &route.container_name).await;
        }
    }
    registered
}

/// Auto-register environment links after a compose stack deploy.
/// Replaces any existing links for the same stack.
pub(super) async fn auto_register_stack_links(
    state: &Arc<AppState>,
    _dir: &std::path::Path,
    groups: &[orca_core::config::StackLinkGroup],
) {
    if groups.is_empty() {
        return;
    }
    let stack_name = groups.first().map(|g| g.stack.as_str()).unwrap_or("");
    let mut config = state.config.lock().await;
    // Remove existing links for this stack
    config.gateway.stack_links.retain(|g| g.stack != stack_name);
    config.gateway.stack_links.extend(groups.iter().cloned());
    if let Err(e) = config.save() {
        tracing::warn!("Failed to save config after registering stack links: {e}");
    }
}

/// GET /stacks/dir/{name} — returns the stack directory path for a given stack name.
async fn get_stack_dir(Path(name): Path<String>) -> Result<impl IntoResponse, ApiError> {
    validate_stack_name(&name)?;
    let base = stacks_base_dir();
    let dir = base.join(&name);
    if !dir.starts_with(&base) {
        return Err(anyhow::anyhow!("stack path is outside stacks directory").into());
    }
    Ok(Json(serde_json::json!({
        "name": name,
        "path": dir.to_string_lossy(),
        "exists": dir.exists(),
    })))
}

/// Validate a compose project / stack name against Docker Compose rules.
/// Letters, digits, hyphens, underscores only; must not be empty or `..`/`.`.
pub(super) fn validate_stack_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.len() > 128 {
        anyhow::bail!("invalid stack name");
    }
    if name == "." || name == ".." {
        anyhow::bail!("invalid stack name");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        anyhow::bail!("stack name contains invalid characters");
    }
    Ok(())
}

/// PATCH /stacks/{name}/env — update a single env var in the stack's .env file.
async fn update_stack_env(
    Path(name): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, ApiError> {
    validate_stack_name(&name)?;

    let key = body["key"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing 'key' field"))?;
    let value = body["value"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing 'value' field"))?;

    // Validate key is a reasonable env var name
    if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(anyhow::anyhow!("Invalid env var name: {key}").into());
    }
    // Reject newlines in value — would let the attacker inject additional
    // env vars beyond the one they're "editing".
    if value.contains('\n') || value.contains('\r') {
        return Err(anyhow::anyhow!("env value must not contain newlines").into());
    }

    let stack_dir = stacks_base_dir().join(&name);
    // Belt-and-braces: ensure the resolved path is actually inside the base
    // dir. Rejects any odd edge case where validate_stack_name missed
    // something.
    let base = stacks_base_dir();
    if !stack_dir.starts_with(&base) {
        return Err(anyhow::anyhow!("stack path is outside stacks directory").into());
    }
    if !stack_dir.exists() {
        return Err(anyhow::anyhow!("Stack directory not found: {name}").into());
    }

    let env_path = stack_dir.join(".env");
    let mut lines: Vec<String> = if env_path.exists() {
        std::fs::read_to_string(&env_path)
            .map_err(|e| anyhow::anyhow!("Failed to read .env: {e}"))?
            .lines()
            .map(|l| l.to_string())
            .collect()
    } else {
        Vec::new()
    };

    // Update existing key or append
    let prefix = format!("{key}=");
    let new_line = format!("{key}={value}");
    let mut found = false;
    for line in &mut lines {
        if line.starts_with(&prefix) {
            *line = new_line.clone();
            found = true;
            break;
        }
    }
    if !found {
        lines.push(new_line);
    }

    let content = lines.join("\n") + "\n";
    // A new .env is readable by its owner only; one that exists keeps its
    // mode, since a container may read a mounted .env as another user.
    write_env_file(&env_path, &content).map_err(|e| anyhow::anyhow!("Failed to write .env: {e}"))?;

    tracing::info!("Updated {key} in {}", env_path.display());
    Ok(Json(serde_json::json!({ "ok": true, "key": key })))
}

/// Write `.env` content, creating the file with mode 600. `mode` only
/// applies on creation, so an existing file keeps its permissions.
fn write_env_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?.write_all(content.as_bytes())
}

/// The project name `docker compose` gives a folder's stack (its compose
/// file's `name:`, or the folder's), when compose can read it.
pub(crate) async fn compose_project_name(state: &AppState, dir: &std::path::Path) -> Option<String> {
    let program = match state.rt().await.detect_runtime().await {
        orca_core::runtime::RuntimeKind::Podman => "podman",
        orca_core::runtime::RuntimeKind::Docker => "docker",
    };
    let out = crate::dev::ops::runtime_cli(state, program)
        .await
        .current_dir(dir)
        .args(["compose", "config", "--format", "json"])
        .on_engine()
        .output()
        .await
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v["name"].as_str().filter(|n| !n.is_empty()).map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deploy_takes_a_project_folder_or_a_compose_file() {
        let dir = std::env::temp_dir().join(format!("orca-deploy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let p = dir.to_string_lossy().to_string();
        assert!(deploy_target(&p).unwrap_err().to_string().contains("no compose file"));
        std::fs::write(dir.join("compose.yaml"), "services: {}\n").unwrap();
        assert_eq!(deploy_target(&p).unwrap(), (dir.clone(), None));
        let file = dir.join("compose.yaml");
        assert_eq!(
            deploy_target(&file.to_string_lossy()).unwrap(),
            (dir.clone(), Some(file.to_string_lossy().to_string()))
        );
        // orca.yaml's compose list wins over what Compose would find.
        std::fs::create_dir_all(dir.join("docker")).unwrap();
        std::fs::write(dir.join("docker/dev.yml"), "services: {}\n").unwrap();
        std::fs::write(dir.join("orca.yaml"), "compose: [docker/dev.yml]\n").unwrap();
        assert_eq!(
            deploy_target(&p).unwrap(),
            (
                dir.clone(),
                Some(dir.join("docker/dev.yml").to_string_lossy().to_string())
            )
        );
        assert!(deploy_target("relative/path").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- parse_orca_yaml_gateway_routes tests ----
    #[test]
    fn test_parse_orca_yaml_gateway_routes_basic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
gateway:
  - hostname: app
    service: frontend
    port: 3000
  - hostname: api
    service: backend
    port: 8080
"#,
        )
        .unwrap();

        let routes = parse_orca_yaml_gateway_routes(dir.path()).unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0].hostname, "app");
        assert_eq!(routes[0].service, "frontend");
        assert_eq!(routes[0].port, 3000);
        assert!(routes[0].path.is_none());
        assert_eq!(routes[1].hostname, "api");
        assert_eq!(routes[1].service, "backend");
        assert_eq!(routes[1].port, 8080);
    }

    #[test]
    fn test_parse_orca_yaml_gateway_routes_with_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
gateway:
  - hostname: app
    service: frontend
    port: 3000
  - hostname: app
    path: /api/*
    service: backend
    port: 8080
"#,
        )
        .unwrap();

        let routes = parse_orca_yaml_gateway_routes(dir.path()).unwrap();
        assert_eq!(routes.len(), 2);
        assert!(routes[0].path.is_none());
        assert_eq!(routes[1].path, Some("/api/*".to_string()));
    }

    #[test]
    fn test_parse_orca_yaml_gateway_routes_missing_required_fields() {
        let dir = tempfile::tempdir().unwrap();
        // Missing "service" field — should be skipped
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
gateway:
  - hostname: app
    port: 3000
"#,
        )
        .unwrap();

        let result = parse_orca_yaml_gateway_routes(dir.path());
        assert!(result.is_none(), "Should return None when required fields are missing");
    }

    #[test]
    fn test_parse_orca_yaml_gateway_routes_empty_gateway() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
gateway: []
"#,
        )
        .unwrap();

        let result = parse_orca_yaml_gateway_routes(dir.path());
        assert!(result.is_none(), "Empty gateway array should return None");
    }

    #[test]
    fn test_parse_orca_yaml_gateway_routes_no_gateway_section() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
links:
  Frontend:
    - name: Web App
      local: webapp
"#,
        )
        .unwrap();

        let result = parse_orca_yaml_gateway_routes(dir.path());
        assert!(result.is_none(), "No gateway section should return None");
    }

    #[test]
    fn test_parse_orca_yaml_gateway_routes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let result = parse_orca_yaml_gateway_routes(dir.path());
        assert!(result.is_none(), "No orca.yaml should return None");
    }

    #[test]
    fn test_parse_orca_yaml_gateway_routes_malformed_yaml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("orca.yaml"), "{{{{invalid yaml!!!!").unwrap();

        let result = parse_orca_yaml_gateway_routes(dir.path());
        assert!(result.is_none(), "Malformed YAML should return None, not panic");
    }

    #[test]
    fn test_parse_orca_yaml_gateway_routes_partial_entries() {
        let dir = tempfile::tempdir().unwrap();
        // One valid entry, one missing port
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
gateway:
  - hostname: good
    service: frontend
    port: 3000
  - hostname: bad
    service: backend
"#,
        )
        .unwrap();

        let routes = parse_orca_yaml_gateway_routes(dir.path()).unwrap();
        assert_eq!(routes.len(), 1, "Should only include valid entries");
        assert_eq!(routes[0].hostname, "good");
    }

    // ---- parse_orca_yaml_links tests ----
    #[test]
    fn test_parse_orca_yaml_links_basic() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
links:
  Storefront:
    - name: Web App
      local: storefront
      staging: https://staging.example.com
  Admin:
    - name: Admin Panel
      local: admin
      production: https://admin.example.com
"#,
        )
        .unwrap();

        let groups = parse_orca_yaml_links(dir.path()).unwrap();
        assert_eq!(groups.len(), 2);

        // Stack name should be the directory name
        let stack_name = dir.path().file_name().unwrap().to_str().unwrap().to_string();

        let storefront = groups.iter().find(|g| g.group == "Storefront").unwrap();
        assert_eq!(storefront.stack, stack_name);
        assert_eq!(storefront.links.len(), 1);
        assert_eq!(storefront.links[0].name, "Web App");
        assert_eq!(storefront.links[0].urls["local"], "storefront");
        assert_eq!(storefront.links[0].urls["staging"], "https://staging.example.com");

        let admin = groups.iter().find(|g| g.group == "Admin").unwrap();
        assert_eq!(admin.links[0].name, "Admin Panel");
        assert_eq!(admin.links[0].urls["local"], "admin");
        assert_eq!(admin.links[0].urls["production"], "https://admin.example.com");
    }

    #[test]
    fn test_parse_orca_yaml_links_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
gateway:
  - hostname: app
    service: frontend
    port: 3000
"#,
        )
        .unwrap();

        let result = parse_orca_yaml_links(dir.path());
        assert!(result.is_none(), "No links section should return None");
    }

    #[test]
    fn test_parse_orca_yaml_links_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let result = parse_orca_yaml_links(dir.path());
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_orca_yaml_links_malformed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("orca.yaml"), "not: [valid: {yaml").unwrap();
        let result = parse_orca_yaml_links(dir.path());
        assert!(result.is_none(), "Malformed YAML should return None");
    }

    #[test]
    fn test_parse_orca_yaml_links_skips_empty_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
links:
  Group:
    - name: ""
      local: something
    - name: Valid
      local: valid-host
"#,
        )
        .unwrap();

        let groups = parse_orca_yaml_links(dir.path()).unwrap();
        assert_eq!(groups[0].links.len(), 1);
        assert_eq!(groups[0].links[0].name, "Valid");
    }

    #[test]
    fn test_parse_orca_yaml_links_multiple_environments() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("orca.yaml"),
            r#"
links:
  Services:
    - name: API
      local: api
      staging: https://api.staging.example.com
      production: https://api.example.com
"#,
        )
        .unwrap();

        let groups = parse_orca_yaml_links(dir.path()).unwrap();
        assert_eq!(groups[0].links[0].urls.len(), 3);
        assert!(groups[0].links[0].urls.contains_key("local"));
        assert!(groups[0].links[0].urls.contains_key("staging"));
        assert!(groups[0].links[0].urls.contains_key("production"));
    }
}
