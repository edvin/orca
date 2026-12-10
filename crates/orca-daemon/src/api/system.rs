//! Health, events, machines, the environment check, system health and shutdown, general and Lima settings, cleanup and reconnecting to the engine.

use orca_backend_common::wsl::OnEngine;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{get, post},
};
use orca_core::image::ImageManager;
use orca_core::machine::{MachineBackend, MachineConfig, MachineInfo, MachineState};
use orca_core::runtime::ContainerRuntime;
use orca_core::volume::VolumeManager;
use serde::{Deserialize, Serialize};

use crate::state::AppState;

use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/health", get(health))
        .route("/events", get(events_stream))
        // Machines
        .route("/machines", get(list_machines))
        .route("/machines/{name}", get(inspect_machine))
        // Environment
        .route("/environment/status", get(env_status))
        .route("/environment/fix", post(env_fix))
        .route("/environment/fix-stream", post(env_fix_stream))
        .route("/environment/vm-console", get(vm_console))
        // System health
        .route("/system/health", get(system_health))
        .route("/system/host-uid", get(host_uid))
        .route("/system/shutdown", post(shutdown))
        .route(
            "/settings/general",
            get(get_general_settings).post(save_general_settings),
        )
        .route("/settings/cleanup", post(cleanup))
        .route("/settings/reconnect", post(reconnect_runtime))
        .route("/settings/lima", get(get_lima_settings).post(save_lima_settings))
}

/// Serialises Lima VM edits so two concurrent /settings/lima POSTs
/// can't race `limactl edit --set` and corrupt `lima.yaml`.
static LIMA_SETTINGS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// --- Health ---

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
    })
}

// --- Events (SSE) ---

async fn events_stream(
    State(state): State<Arc<AppState>>,
) -> Sse<impl tokio_stream::Stream<Item = Result<SseEvent, Infallible>>> {
    use tokio::sync::broadcast::error::RecvError;
    let mut rx = state.events_tx.subscribe();

    let stream = async_stream::stream! {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    if let Ok(json) = serde_json::to_string(&event) {
                        yield Ok(SseEvent::default()
                            .event(event_type_name(&event.kind))
                            .data(json));
                    }
                }
                // A slow SSE client caused a lag — skip the dropped events
                // but keep the subscription alive instead of disconnecting.
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    };

    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive"))
}

fn event_type_name(kind: &orca_core::event::EventKind) -> &'static str {
    use orca_core::event::EventKind::*;
    match kind {
        ContainerCreated { .. } => "container.created",
        ContainerStarted { .. } => "container.started",
        ContainerStopped { .. } => "container.stopped",
        ContainerRemoved { .. } => "container.removed",
        ContainerDied { .. } => "container.died",
        MachineStarted { .. } => "machine.started",
        MachineStopped { .. } => "machine.stopped",
        MachineError { .. } => "machine.error",
        ImagePulled { .. } => "image.pulled",
        ImageRemoved { .. } => "image.removed",
        VolumeCreated { .. } => "volume.created",
        VolumeRemoved { .. } => "volume.removed",
        BuildStarted { .. } => "build.started",
        BuildCompleted { .. } => "build.completed",
        DevInstance { .. } => "dev.instance",
        UpdatePrompt { .. } => "update.prompt",
        Unknown => "unknown",
    }
}

// --- Machines ---

async fn list_machines(State(_state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(vec![native_machine_info()]))
}

async fn inspect_machine(
    State(_state): State<Arc<AppState>>,
    Path(_name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(native_machine_info()))
}

fn native_machine_info() -> MachineInfo {
    let cpus = std::thread::available_parallelism()
        .map(|p| p.get() as u32)
        .unwrap_or(1);
    let memory_mb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|c| {
            c.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .map(|kb| kb / 1024)
        .unwrap_or(0);

    MachineInfo {
        name: "native".into(),
        state: MachineState::Running,
        config: MachineConfig {
            name: "native".into(),
            cpus,
            memory_mb,
            disk_gb: 0,
            runtime: orca_core::runtime::RuntimeKind::Docker,
            mounts: vec![],
        },
        backend: MachineBackend::Native,
    }
}

// --- Environment ---

async fn env_status(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let starting = state.engine_starting.load(std::sync::atomic::Ordering::Relaxed);
    let status =
        orca_backend_common::environment::check_environment(other_engine(&state).await.as_deref(), starting).await;
    Ok(Json(status))
}

/// GET /environment/vm-console: the end of Orca's VM's console (macOS),
/// where its boot shows. `{vm, text}`; `vm` is null without a Lima VM.
async fn vm_console() -> Json<serde_json::Value> {
    let vm = orca_core::vm_boot::lima_vm();
    let text = vm.as_deref().and_then(|vm| orca_core::vm_boot::console_tail(vm, 200));
    Json(serde_json::json!({ "vm": vm, "text": text }))
}

#[derive(Deserialize)]
struct FixRequest {
    action: String,
}

async fn env_fix(
    State(state): State<Arc<AppState>>,
    Json(body): Json<FixRequest>,
) -> Result<impl IntoResponse, ApiError> {
    tracing::info!("env_fix: action={}", body.action);
    let output = orca_backend_common::environment::run_fix(&body.action).await;
    // A fix may have restarted or updated the engine.
    state.rt().await.forget_version().await;
    let output = output?;
    tracing::info!("env_fix: completed, output_len={}", output.len());
    Ok(Json(serde_json::json!({ "output": output })))
}

async fn env_fix_stream(State(state): State<Arc<AppState>>, Json(body): Json<FixRequest>) -> impl IntoResponse {
    tracing::info!("env_fix_stream: action={}", body.action);
    use axum::response::sse::{Event, Sse};
    use futures::StreamExt;
    use tokio_stream::wrappers::ReceiverStream;

    let (tx, rx) = tokio::sync::mpsc::channel::<String>(100);
    let action = body.action.clone();

    tokio::spawn(async move {
        tracing::info!("env_fix_stream: spawned task for action={action}");
        // If the SSE client disconnects, `tx.closed()` resolves and we
        // abort the long-running fix instead of running to completion
        // with nobody listening.
        let fix_fut = async {
            let res = orca_backend_common::environment::run_fix_streaming(&action, tx.clone()).await;
            // A fix may have restarted or updated the engine.
            state.rt().await.forget_version().await;
            res
        };
        tokio::select! {
            res = fix_fut => match res {
                Ok(_) => {
                    tracing::info!("env_fix_stream: action={action} completed successfully");
                    let _ = tx.send("[DONE]".into()).await;
                }
                Err(e) => {
                    tracing::error!("env_fix_stream: action={action} failed: {e}");
                    for line in e.to_string().lines() {
                        let _ = tx.send(line.to_string()).await;
                    }
                    let _ = tx.send("[ERROR]".into()).await;
                }
            },
            _ = tx.closed() => {
                tracing::info!("env_fix_stream: action={action} aborted (client disconnected)");
            }
        }
    });

    let stream = ReceiverStream::new(rx).map(|line| Ok::<_, std::convert::Infallible>(Event::default().data(line)));

    Sse::new(stream)
}

// --- Docker Desktop Migration ---

/// macOS: the socket of the engine Orca uses instead of its own VM, from
/// `DOCKER_HOST` or Settings. `None` is Orca's VM (and anything off macOS).
pub(crate) async fn other_engine(state: &AppState) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    if let Ok(host) = std::env::var("DOCKER_HOST")
        && let Some(path) = host.strip_prefix("unix://")
    {
        return Some(path.to_string());
    }
    match state.config.lock().await.engine.clone() {
        Some(orca_core::config::EngineChoice::Socket { path, .. }) => Some(path),
        _ => None,
    }
}

// --- System Health ---

#[derive(Deserialize)]
pub(super) struct HealthQuery {
    /// `1` or `true` recomputes the engine's disk usage instead of reusing the cached figures.
    pub(super) refresh: Option<String>,
}

async fn system_health(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HealthQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let refresh = matches!(q.refresh.as_deref(), Some("1" | "true"));
    Ok(Json(system_health_report(&state, refresh).await))
}

/// Set by `POST /system/shutdown`: the daemon stops taking connections,
/// lets requests underway finish, saves its config and exits.
pub(crate) static SHUTDOWN: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Ask the daemon to stop gracefully. The app calls this before it quits;
/// SIGTERM and Ctrl-C do the same.
async fn shutdown() -> impl IntoResponse {
    tracing::info!("Shutdown requested over the API");
    SHUTDOWN.notify_one();
    (StatusCode::ACCEPTED, Json(serde_json::json!({ "status": "stopping" })))
}

/// Health as the GUI and agents see it. Polled every few seconds, so it
/// checks the connection with `/_ping`, takes the version from the runtime's
/// cache (each `GET /version` leaks memory in rootless dockerd) and the disk
/// usage from the runtime's cache too, never waiting for it (`refresh`
/// recomputes it and waits).
pub(crate) async fn system_health_report(state: &AppState, refresh: bool) -> orca_core::environment::SystemHealth {
    let rt = state.rt().await;
    let connected = rt.docker.ping().await.is_ok();
    let disk = if !connected {
        None
    } else if refresh {
        rt.disk_usage(true)
            .await
            .inspect_err(|e| tracing::debug!("system/df failed: {e}"))
            .ok()
    } else {
        rt.cached_disk_usage()
    };
    let mut health = orca_backend_common::environment::check_system_health(connected, disk).await;
    #[cfg(windows)]
    if let Some(w) = crate::host_relay::firewall_warning() {
        health.warnings.push(w);
    }
    // Changes to the VM's lima.yaml that the startup reconcile gave up on.
    health
        .warnings
        .extend(crate::lima::failed_patch_warnings(&crate::lima::load_state()));

    if connected {
        if let Ok(version) = rt.server_version().await {
            let rootless = version
                .components
                .iter()
                .flatten()
                .any(|c| c.name.eq_ignore_ascii_case("rootlesskit"));
            if rootless
                && let Some(v) = version.version.as_deref()
                && orca_backend_common::environment::engine_has_rootless_leak(v)
            {
                let (a, b, c) = orca_backend_common::environment::ROOTLESS_LEAK_FIXED_IN;
                health.warnings.push(format!(
                    "Docker Engine {v} leaks memory (fixed in {a}.{b}.{c}). Update it on the System Health page."
                ));
            }
            health.docker_version = version.version;
            health.os = version.os;
            health.arch = version.arch;
        }
        health
            .warnings
            .retain(|w| !w.contains("not running") && !w.contains("not reachable") && !w.contains("Restart"));
    } else {
        // The daemon's connection is dead. Docker might still be running
        // (e.g. in WSL) but the daemon can't reach it.
        health.docker_connected = false;
        if state.engine_starting.load(std::sync::atomic::Ordering::Relaxed) {
            health
                .warnings
                .retain(|w| !w.contains("not running") && !w.contains("not reachable"));
            health.warnings.push(
                "Orca's engine is starting. After a restart its VM can take a few minutes; Orca connects by itself."
                    .to_string(),
            );
            return health;
        }

        // Check if Docker is available via other means
        let choice = state.config.lock().await.engine.clone();
        if crate::engine::reachable(choice.as_ref()).await {
            // Docker IS running but daemon can't connect — show as disconnected
            // with a clear warning
            health
                .warnings
                .retain(|w| !w.contains("not running") && !w.contains("not reachable"));
            health
                .warnings
                .push("Docker is running but Orca is disconnected. Click 'Restart Docker' to reconnect.".to_string());
        }
    }

    health
}

/// Returns the host UID:GID so the frontend can offer "Run as host user" for bind mounts.
async fn host_uid() -> Json<serde_json::Value> {
    let platform = std::env::consts::OS;

    #[cfg(unix)]
    {
        // Safe: getuid/getgid are always-safe POSIX calls
        let uid = nix_uid();
        let gid = nix_gid();
        Json(serde_json::json!({
            "uid": uid,
            "gid": gid,
            "user": format!("{uid}:{gid}"),
            "platform": platform,
        }))
    }
    #[cfg(not(unix))]
    {
        Json(serde_json::json!({
            "uid": null,
            "gid": null,
            "user": null,
            "platform": platform,
        }))
    }
}

#[cfg(unix)]
fn nix_uid() -> u32 {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

#[cfg(unix)]
fn nix_gid() -> u32 {
    std::process::Command::new("id")
        .arg("-g")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

// --- General Settings ---

#[derive(Deserialize)]
struct GeneralSettingsRequest {
    start_on_login: bool,
    show_tray_icon: bool,
    #[serde(default = "default_true_fn")]
    show_in_dock: bool,
    telemetry: bool,
    #[serde(default = "default_true_fn")]
    intercept_docker_desktop_urls: bool,
}

fn default_true_fn() -> bool {
    true
}

async fn get_general_settings(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    Ok(Json(serde_json::json!({
        "start_on_login": config.start_on_login,
        "show_tray_icon": config.show_tray_icon,
        "show_in_dock": config.show_in_dock,
        "telemetry": config.telemetry,
        "intercept_docker_desktop_urls": config.intercept_docker_desktop_urls,
    })))
}

async fn save_general_settings(
    State(state): State<Arc<AppState>>,
    Json(body): Json<GeneralSettingsRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    config.start_on_login = body.start_on_login;
    config.show_tray_icon = body.show_tray_icon;
    config.show_in_dock = body.show_in_dock;
    config.telemetry = body.telemetry;
    config.intercept_docker_desktop_urls = body.intercept_docker_desktop_urls;
    config
        .save()
        .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

// --- Lima VM Settings ---

#[derive(Deserialize)]
struct LimaSettingsRequest {
    name: String,
    cpus: u32,
    memory_gib: u32,
    disk_gib: u32,
}

async fn get_lima_settings() -> Result<impl IntoResponse, ApiError> {
    let memory_default = orca_backend_common::environment::detect_lima_memory_default().await;
    let output = tokio::process::Command::new("limactl")
        .args(["list", "--json"])
        .env(
            "PATH",
            format!(
                "/opt/homebrew/bin:/usr/local/bin:{}",
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("limactl failed: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    // limactl list --json outputs one JSON object per line (NDJSON)
    let vms: Vec<serde_json::Value> = stdout
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();

    let vm = vms
        .iter()
        .find(|v| v["name"].as_str() == Some("orca") || v["name"].as_str() == Some("docker"));

    if let Some(vm) = vm {
        Ok(Json(serde_json::json!({
            "available": true,
            "name": vm["name"],
            "status": vm["status"],
            "cpus": vm["cpus"],
            "memory": vm["memory"],
            "disk": vm["disk"],
            "recommended_memory_gib": memory_default.memory_gib,
            "host_memory_gib": memory_default.host_memory_gib,
        })))
    } else {
        Ok(Json(serde_json::json!({
            "available": false,
            "recommended_memory_gib": memory_default.memory_gib,
            "host_memory_gib": memory_default.host_memory_gib,
        })))
    }
}

async fn save_lima_settings(Json(body): Json<LimaSettingsRequest>) -> Result<impl IntoResponse, ApiError> {
    // Validate the VM name so it can't be misinterpreted as a limactl flag
    // (a name starting with `-` would), and so odd characters don't leak
    // into subprocess argv.
    if body.name.is_empty()
        || body.name.len() > 64
        || body.name.starts_with('-')
        || body.name.starts_with('.')
        || !body
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(anyhow::anyhow!("invalid lima VM name").into());
    }
    if body.cpus == 0 {
        return Err(anyhow::anyhow!("cpus must be at least 1").into());
    }
    if body.memory_gib < 2 {
        return Err(anyhow::anyhow!("Lima VM memory must be at least 2 GiB").into());
    }
    if body.disk_gib < 10 {
        return Err(anyhow::anyhow!("Lima VM disk must be at least 10 GiB").into());
    }
    let memory_default = orca_backend_common::environment::detect_lima_memory_default().await;
    if let Some(host_memory_gib) = memory_default.host_memory_gib
        && body.memory_gib > host_memory_gib
    {
        return Err(anyhow::anyhow!(
            "Lima VM memory ({} GiB) exceeds this Mac's physical memory ({} GiB)",
            body.memory_gib,
            host_memory_gib
        )
        .into());
    }

    // Only one Lima edit at a time — `limactl edit --set` rewrites
    // lima.yaml, so concurrent callers can corrupt it.
    let _lima_guard = LIMA_SETTINGS_LOCK.lock().await;
    // A failed edit or start puts the previous settings back and starts the
    // VM again, so a change never leaves it stopped.
    let ctl = crate::lima::RealLimaCtl {
        timeout: Duration::from_secs(120),
    };
    crate::lima::change_resources(&ctl, &body.name, body.cpus, body.memory_gib, body.disk_gib)
        .await
        .map_err(|e| anyhow::anyhow!("Couldn't change the VM's resources: {e}"))?;

    Ok(Json(serde_json::json!({ "status": "ok" })))
}

// --- Cleanup ---

#[derive(Deserialize)]
struct CleanupRequest {
    /// What to clean up: "config", "vms", "templates", "all",
    /// or Docker resource scopes: "containers", "images", "volumes", "networks", "build_cache"
    #[serde(default)]
    scope: String,
}

async fn cleanup(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CleanupRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut log = Vec::new();
    let scope = body.scope.as_str();

    // Stop and delete Lima VMs (macOS)
    if scope == "vms" || scope == "all" {
        #[cfg(target_os = "macos")]
        {
            use std::process::Stdio;
            log.push("Removing Orca's Lima VM...".to_string());
            let output = tokio::process::Command::new("limactl")
                .args(["list", "--json"])
                .stdout(Stdio::piped())
                .output()
                .await;

            if let Ok(out) = output {
                let stdout = String::from_utf8_lossy(&out.stdout);
                for line in stdout.lines() {
                    // Only Orca's own VM: other Lima VMs on this Mac aren't ours to delete.
                    if let Ok(vm) = serde_json::from_str::<serde_json::Value>(line)
                        && let Some(name) = vm.get("name").and_then(|n| n.as_str())
                        && name == "orca"
                    {
                        log.push(format!("  Stopping VM '{name}'..."));
                        let _ = tokio::process::Command::new("limactl")
                            .args(["stop", name])
                            .output()
                            .await;
                        log.push(format!("  Deleting VM '{name}'..."));
                        let _ = tokio::process::Command::new("limactl")
                            .args(["delete", name])
                            .output()
                            .await;
                    }
                }
            }
        }

        // Remove Docker TCP override (Windows/WSL)
        #[cfg(target_os = "windows")]
        {
            log.push("Removing Docker TCP override from WSL...".to_string());
            let _ = tokio::process::Command::new("wsl")
                .args([
                    "-u",
                    "root",
                    "--",
                    "rm",
                    "-f",
                    "/etc/systemd/system/docker.service.d/override.conf",
                ])
                .output()
                .await;
            let _ = tokio::process::Command::new("wsl")
                .args(["-u", "root", "--", "systemctl", "daemon-reload"])
                .output()
                .await;
            log.push("  Done".to_string());
        }
    }

    // Remove user templates
    if scope == "templates" || scope == "all" {
        let config_dir = orca_core::config::OrcaConfig::config_path()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        let templates_path = config_dir.join("templates.json");
        if templates_path.exists() {
            let _ = std::fs::remove_file(&templates_path);
            log.push("Removed user templates".to_string());
        }
    }

    // Remove config
    if scope == "config" || scope == "all" {
        let config_path = orca_core::config::OrcaConfig::config_path()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        if config_path.exists() {
            log.push(format!("Removing config at {}", config_path.display()));
            let _ = std::fs::remove_dir_all(&config_path);
        }
    }

    // Docker resource pruning: stopped containers
    if scope == "containers" {
        let containers = state.rt().await.list_containers(true).await?;
        let mut removed = 0u64;
        for c in &containers {
            if matches!(
                c.state,
                orca_core::runtime::ContainerState::Exited
                    | orca_core::runtime::ContainerState::Dead
                    | orca_core::runtime::ContainerState::Created
            ) {
                if let Err(e) = state.rt().await.remove_container(&c.id, true).await {
                    log.push(format!(
                        "Failed to remove container {}: {e}",
                        &c.id[..12.min(c.id.len())]
                    ));
                } else {
                    removed += 1;
                }
            }
        }
        log.push(format!("Removed {removed} stopped container(s)"));
    }

    // Docker resource pruning: images
    if scope == "images" {
        match ImageManager::prune(state.rt().await.as_ref()).await {
            Ok(result) => {
                let count = result.images_deleted.len();
                let bytes = result.space_reclaimed;
                log.push(format!("Removed {count} image(s), reclaimed {bytes} bytes"));
            }
            Err(e) => log.push(format!("Failed to prune images: {e}")),
        }
    }

    // Docker resource pruning: volumes
    if scope == "volumes" {
        match VolumeManager::prune(state.rt().await.as_ref()).await {
            Ok(bytes) => log.push(format!("Pruned volumes, reclaimed {bytes} bytes")),
            Err(e) => log.push(format!("Failed to prune volumes: {e}")),
        }
    }

    // Docker resource pruning: networks
    if scope == "networks" {
        match state.rt().await.docker.prune_networks::<String>(None).await {
            Ok(result) => {
                let count = result.networks_deleted.map(|n| n.len()).unwrap_or(0);
                log.push(format!("Removed {count} unused network(s)"));
            }
            Err(e) => log.push(format!("Failed to prune networks: {e}")),
        }
    }

    // Docker resource pruning: build cache (via CLI since bollard doesn't expose this)
    if scope == "build_cache" {
        use std::process::Stdio;
        let runtime_cmd = if state.rt().await.kind() == orca_core::runtime::RuntimeKind::Podman {
            "podman"
        } else {
            "docker"
        };
        // Orca's engine, not whatever the user's docker context says.
        match crate::dev::ops::runtime_cli(&state, runtime_cmd)
            .await
            .args(["builder", "prune", "-f"])
            .on_engine()
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
        {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if output.status.success() {
                    let reclaimed_line = stdout
                        .lines()
                        .find(|l| l.contains("reclaimed") || l.contains("Total:"))
                        .unwrap_or("Build cache cleared");
                    log.push(reclaimed_line.to_string());
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    log.push(format!("Build cache prune failed: {stderr}"));
                }
            }
            Err(e) => log.push(format!("Failed to run build cache prune: {e}")),
        }
    }

    if log.is_empty() {
        log.push("Nothing to clean up".to_string());
    }
    state.rt().await.forget_disk();

    Ok(Json(serde_json::json!({ "log": log })))
}

// --- Runtime Reconnect ---

/// Find the engine again and connect to it, logging what was tried.
async fn reconnect_runtime(State(state): State<Arc<AppState>>) -> Result<Json<serde_json::Value>, ApiError> {
    Ok(Json(crate::engine::reconnect(&state).await))
}
