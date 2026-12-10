//! Volumes: list, create, remove, their files, the containers using them and their sizes.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get},
};
use orca_core::runtime::ContainerRuntime;
use orca_core::volume::VolumeManager;
use serde::Deserialize;

use crate::state::AppState;

use super::system::HealthQuery;
use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Volumes
        .route("/volumes", get(list_volumes).post(create_volume_handler))
        .route("/volumes/{name}", get(inspect_volume))
        .route("/volumes/{name}", delete(remove_volume))
        .route("/volumes/{name}/files", get(volume_list_files))
        .route("/volumes/{name}/file", get(volume_read_file))
        .route("/volumes/{name}/containers", get(volume_containers))
        .route("/volumes/sizes", get(volume_sizes))
}

// --- Volumes ---

async fn list_volumes(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let volumes = VolumeManager::list(state.rt().await.as_ref()).await?;
    Ok(Json(volumes))
}

async fn inspect_volume(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let volume = VolumeManager::inspect(state.rt().await.as_ref(), &name).await?;
    Ok(Json(volume))
}

async fn remove_volume(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let rt = state.rt().await;
    VolumeManager::remove(rt.as_ref(), &name, false).await?;
    rt.forget_disk();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct CreateVolumeRequest {
    name: String,
    #[serde(default = "default_local_driver")]
    driver: String,
    #[serde(default)]
    labels: serde_json::Value,
}

fn default_local_driver() -> String {
    "local".to_string()
}

async fn create_volume_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateVolumeRequest>,
) -> Result<impl IntoResponse, ApiError> {
    // Accept labels as either Vec<String> (KEY=value) or HashMap
    let labels: std::collections::HashMap<String, String> = match &body.labels {
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .filter_map(|s| {
                let mut parts = s.splitn(2, '=');
                let key = parts.next()?.to_string();
                let val = parts.next().unwrap_or("").to_string();
                Some((key, val))
            })
            .collect(),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
            .collect(),
        _ => std::collections::HashMap::new(),
    };

    let volume = VolumeManager::create(state.rt().await.as_ref(), &body.name, labels).await?;
    Ok((StatusCode::CREATED, Json(volume)))
}

// --- Volume File Browsing ---

#[derive(Deserialize)]
pub(super) struct VolumeFilesQuery {
    #[serde(default)]
    pub(super) path: Option<String>,
}

async fn volume_list_files(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<VolumeFilesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    use orca_core::runtime::{ContainerCreateOpts, VolumeMount};

    let subpath = query.path.unwrap_or_default();
    let sanitized: String = subpath
        .split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .collect::<Vec<_>>()
        .join("/");
    let data_path = if sanitized.is_empty() {
        "/data".to_string()
    } else {
        format!("/data/{}", sanitized)
    };

    // Ensure alpine is available
    ensure_image(&state, "alpine:latest").await?;

    // Create a temporary container to list files
    let opts = ContainerCreateOpts {
        image: "alpine:latest".to_string(),
        name: None,
        command: vec!["ls".to_string(), "-la".to_string(), data_path.clone()],
        env: HashMap::new(),
        ports: vec![],
        volumes: vec![VolumeMount {
            source: name.clone(),
            target: "/data".to_string(),
            read_only: true,
        }],
        labels: HashMap::new(),
        restart_policy: None,
        network: None,
        detach: false,
        entrypoint: None,
        remove_on_exit: false,
        cpu_limit: None,
        memory_limit: None,
        memory_swap: None,
        gpu: false,
        user: None,
        extra_hosts: vec![],
    };

    let id = state.rt().await.create_container(opts).await?;

    // Wrap start + wait + log collection + inspect in an async block so
    // that the helper container is removed on *every* exit path, not just
    // the happy path. Previously a `?` in any of those steps would leak
    // the container.
    type WorkResult = anyhow::Result<(Vec<String>, Option<i64>)>;
    let work: WorkResult = async {
        state.rt().await.start_container(&id).await?;

        // Wait for container to finish
        {
            use bollard::container::WaitContainerOptions;
            use futures::StreamExt;
            let wait_opts = WaitContainerOptions {
                condition: "not-running",
            };
            let _ = tokio::time::timeout(
                Duration::from_secs(10),
                state.rt().await.docker.wait_container(&id, Some(wait_opts)).next(),
            )
            .await;
        }

        // Collect logs
        let log_rx = state.rt().await.container_logs(&id, false, Some(1000)).await?;
        let mut lines = Vec::new();
        let mut rx = log_rx;
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }

        // Check exit code
        let exit_code = match state.rt().await.inspect_container(&id).await {
            Ok(info) => info.exit_code,
            Err(_) => None,
        };

        Ok((lines, exit_code))
    }
    .await;

    // Clean up the helper container no matter what happened above.
    let _ = state.rt().await.remove_container(&id, true).await;

    let (lines, exit_code) = work?;

    // If the container exited with non-zero, return an error
    if let Some(code) = exit_code
        && code != 0
    {
        // Lines likely contain stderr/error output
        let stderr = lines.join("\n");
        let msg = if stderr.is_empty() {
            format!("Command failed with exit code {code}")
        } else {
            format!("Command failed with exit code {code}: {stderr}")
        };
        return Err(anyhow::anyhow!("{msg}").into());
    }

    // Parse ls -la output into structured data
    let mut entries = Vec::new();
    for line in &lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("total") {
            continue;
        }
        // ls -la columns: permissions links owner group size month day time/year name...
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
            entries.push(serde_json::json!({
                "name": name_part,
                "size": size_str,
                "permissions": permissions,
                "modified": modified,
                "is_dir": is_dir,
            }));
        }
    }

    // Empty entries is valid — directory might just be empty (only . and ..)
    Ok(Json(serde_json::json!({ "entries": entries, "path": sanitized })))
}

async fn volume_read_file(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<VolumeFilesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    use orca_core::runtime::{ContainerCreateOpts, VolumeMount};

    let file_path = query.path.unwrap_or_default();
    let sanitized: String = file_path
        .split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .collect::<Vec<_>>()
        .join("/");
    let data_path = format!("/data/{}", sanitized);

    ensure_image(&state, "alpine:latest").await?;

    let opts = ContainerCreateOpts {
        image: "alpine:latest".to_string(),
        name: None,
        command: vec!["cat".to_string(), data_path],
        env: HashMap::new(),
        ports: vec![],
        volumes: vec![VolumeMount {
            source: name.clone(),
            target: "/data".to_string(),
            read_only: true,
        }],
        labels: HashMap::new(),
        restart_policy: None,
        network: None,
        detach: false,
        entrypoint: None,
        remove_on_exit: false,
        cpu_limit: None,
        memory_limit: None,
        memory_swap: None,
        gpu: false,
        user: None,
        extra_hosts: vec![],
    };

    let id = state.rt().await.create_container(opts).await?;

    // Same pattern as volume_list_files: ensure the helper container is
    // removed even if the middle steps bail with `?`.
    let work: anyhow::Result<Vec<String>> = async {
        state.rt().await.start_container(&id).await?;

        // Wait for container to finish
        {
            use bollard::container::WaitContainerOptions;
            use futures::StreamExt;
            let wait_opts = WaitContainerOptions {
                condition: "not-running",
            };
            let _ = tokio::time::timeout(
                Duration::from_secs(10),
                state.rt().await.docker.wait_container(&id, Some(wait_opts)).next(),
            )
            .await;
        }

        let log_rx = state.rt().await.container_logs(&id, false, Some(10000)).await?;
        let mut lines = Vec::new();
        let mut rx = log_rx;
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }
        Ok(lines)
    }
    .await;

    let _ = state.rt().await.remove_container(&id, true).await;

    let lines = work?;

    Ok(Json(serde_json::json!({ "content": lines.join("\n") })))
}

async fn volume_containers(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let containers = state.rt().await.list_containers(true).await?;
    let using_volume: Vec<_> = containers
        .into_iter()
        .filter(|c| {
            c.mounts.as_ref().is_some_and(|mounts| {
                mounts.iter().any(|m| {
                    m.name.as_deref() == Some(name.as_str())
                        || m.source == name
                        || m.source.ends_with(&format!("/{name}/_data"))
                })
            })
        })
        .collect();

    Ok(Json(using_volume))
}

/// Return disk usage sizes for all volumes via `docker system df`.
/// Volume sizes, from the cached `system df` walk shared with health (it
/// sizes every image, container and volume: seconds of engine CPU).
/// `?refresh=1` walks again.
async fn volume_sizes(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HealthQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let refresh = matches!(q.refresh.as_deref(), Some("1" | "true"));
    let sizes = state
        .rt()
        .await
        .volume_sizes(refresh)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get system df: {e}"))?;
    Ok(Json(serde_json::json!({ "sizes": sizes })))
}
