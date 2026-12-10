//! The build dashboard: builds, their logs and stats, and orca.yaml build targets.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use orca_core::image::ImageManager;
use orca_core::runtime::ContainerRuntime;
use serde::Deserialize;

use crate::state::AppState;

use super::stacks::stacks_base_dir;
use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Builds
        .route("/builds", get(list_builds).post(start_build_endpoint))
        .route("/builds/from-url", post(build_from_url_endpoint))
        .route("/builds/stats", get(build_stats))
        .route("/builds/compare", post(compare_builds))
        .route("/builds/targets", get(list_build_targets))
        .route("/builds/targets/{name}", post(start_build_from_target))
        .route("/builds/{id}", get(get_build).delete(delete_build_endpoint))
        .route("/builds/{id}/logs", get(get_build_logs))
        .route("/builds/{id}/cancel", post(cancel_build))
}

/// Tracks spawned build tasks so `POST /builds/{id}/cancel` can abort
/// them. Entries are removed by the build task itself when it completes.
static BUILD_TASKS: std::sync::OnceLock<tokio::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>>> =
    std::sync::OnceLock::new();

fn build_tasks() -> &'static tokio::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>> {
    BUILD_TASKS.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

// --- Build Dashboard ---

#[derive(Deserialize)]
struct BuildListQuery {
    #[serde(default)]
    status: Option<String>,
}

async fn list_builds(Query(params): Query<BuildListQuery>) -> Result<impl IntoResponse, ApiError> {
    let mut history = crate::build_manager::load_merged_history().await;
    if let Some(status_filter) = &params.status {
        history.retain(|r| {
            let s = serde_json::to_value(&r.status)
                .ok()
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            &s == status_filter
        });
    }
    // Already sorted newest-first by load_merged_history
    Ok(Json(history))
}

#[derive(Deserialize)]
struct StartBuildRequest {
    context_path: String,
    #[serde(default)]
    dockerfile: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    build_args: Option<HashMap<String, String>>,
    #[serde(default)]
    source: Option<String>,
}

async fn start_build_endpoint(
    State(state): State<Arc<AppState>>,
    Json(body): Json<StartBuildRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let tag = body.tag.clone().unwrap_or_default();
    let dockerfile = body.dockerfile.clone().unwrap_or_else(|| "Dockerfile".to_string());
    let build_args_map = body.build_args.clone().unwrap_or_default();
    let source = match body.source.as_deref() {
        Some("file_watch") => orca_core::build::BuildSource::FileWatch,
        Some("scheduled") => orca_core::build::BuildSource::Scheduled,
        Some("webhook") => orca_core::build::BuildSource::Webhook,
        Some("url") => orca_core::build::BuildSource::Url,
        Some("external") => orca_core::build::BuildSource::External,
        _ => orca_core::build::BuildSource::Manual,
    };

    let record = crate::build_manager::start_build(&tag, &body.context_path, &dockerfile, build_args_map, source).await;
    let build_id = record.id.clone();

    // Emit build started event
    let _ = state.events_tx.send(orca_core::event::Event {
        timestamp: chrono::Utc::now().to_rfc3339(),
        kind: orca_core::event::EventKind::BuildStarted {
            id: build_id.clone(),
            tag: tag.clone(),
        },
    });

    // Spawn the actual build in the background
    let rt = state.rt().await;
    let events_tx = state.events_tx.clone();
    let context_path = body.context_path.clone();
    let dockerfile_opt = body.dockerfile.clone();
    let tag_opt = body.tag.clone();
    let build_args_opt = body.build_args.clone();

    let build_id_for_task = build_id.clone();
    // Take the BUILD_TASKS lock BEFORE spawning so the worker can't race
    // us into its `remove` path on a multi-thread runtime. Without this,
    // a fast / cached / trivially-erroring build could complete on
    // another worker thread, hit the `remove(&build_id)` site at the end
    // of the closure before this parent reaches `insert`, find the entry
    // absent, then we'd insert a stale `JoinHandle` that nothing ever
    // cleans up — leaking one entry per rapid build forever.
    //
    // Holding the guard across `tokio::spawn(...)` is safe because the
    // parent does no `.await` between spawn and `insert` below, so the
    // guard drops synchronously after the insert and the worker's
    // `build_tasks().lock().await` can then proceed.
    let mut build_tasks_guard = build_tasks().lock().await;
    let handle = tokio::spawn(async move {
        let build_id = build_id_for_task;
        match ImageManager::build(
            rt.as_ref(),
            &context_path,
            dockerfile_opt.as_deref(),
            tag_opt.as_deref(),
            build_args_opt,
        )
        .await
        {
            Ok(mut rx) => {
                let mut had_error = false;
                let mut error_msg: Option<String> = None;
                let mut image_id: Option<String> = None;

                while let Some(progress) = rx.recv().await {
                    let line = progress.stream.trim_end();
                    if !line.is_empty() {
                        crate::build_manager::append_log(&build_id, line);
                    }
                    if let Some(ref err) = progress.error {
                        had_error = true;
                        error_msg = Some(err.clone());
                        crate::build_manager::append_log(&build_id, &format!("ERROR: {err}"));
                    }
                    if let Some(id) = progress.stream.trim().strip_prefix("Successfully built ") {
                        image_id = Some(id.trim().to_string());
                    }
                }

                let status = if had_error {
                    orca_core::build::BuildStatus::Failed
                } else {
                    orca_core::build::BuildStatus::Success
                };
                crate::build_manager::update_build(&build_id, status.clone(), image_id, error_msg).await;

                let _ = events_tx.send(orca_core::event::Event {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    kind: orca_core::event::EventKind::BuildCompleted {
                        id: build_id.clone(),
                        tag,
                        success: status == orca_core::build::BuildStatus::Success,
                    },
                });
                build_tasks().lock().await.remove(&build_id);
            }
            Err(e) => {
                crate::build_manager::update_build(
                    &build_id,
                    orca_core::build::BuildStatus::Failed,
                    None,
                    Some(e.to_string()),
                )
                .await;
                let _ = events_tx.send(orca_core::event::Event {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    kind: orca_core::event::EventKind::BuildCompleted {
                        id: build_id.clone(),
                        tag,
                        success: false,
                    },
                });
                build_tasks().lock().await.remove(&build_id);
            }
        }
    });
    build_tasks_guard.insert(build_id.clone(), handle);
    drop(build_tasks_guard);

    Ok(Json(record))
}

async fn get_build(Path(id): Path<String>) -> Result<impl IntoResponse, ApiError> {
    // Orca's own builds and BuildKit's others (docker build, compose): the
    // list shows both, so opening one has to find both.
    let history = crate::build_manager::load_merged_history().await;
    let record = history
        .into_iter()
        .find(|r| r.id == id)
        .ok_or_else(|| ApiError(anyhow::anyhow!("Build {id} not found")))?;
    let cache = crate::build_manager::analyze_cache(&record.id);
    let mut value = serde_json::to_value(&record).unwrap_or_default();
    if let (Some(cache), Some(obj)) = (cache, value.as_object_mut()) {
        obj.insert(
            "cache_analysis".to_string(),
            serde_json::json!({
                "total_steps": cache.total_steps,
                "cached_steps": cache.cached_steps,
            }),
        );
    }
    Ok(Json(value))
}

async fn get_build_logs(Path(id): Path<String>) -> Result<impl IntoResponse, ApiError> {
    // Try local log first, then fall back to BuildKit logs for external builds
    let log = if let Some(local_log) = crate::build_manager::get_log(&id) {
        local_log
    } else if id.starts_with("bk-") {
        crate::build_manager::fetch_buildkit_logs(&id).await.unwrap_or_default()
    } else {
        String::new()
    };
    Ok(([(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")], log))
}

async fn delete_build_endpoint(Path(id): Path<String>) -> Result<impl IntoResponse, ApiError> {
    crate::build_manager::delete_build(&id).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_build(Path(id): Path<String>) -> Result<impl IntoResponse, ApiError> {
    crate::build_manager::validate_build_id(&id).map_err(|e| ApiError::bad_request(e.to_string()))?;

    let handle = build_tasks().lock().await.remove(&id);
    match handle {
        Some(h) => {
            h.abort();
            crate::build_manager::update_build(
                &id,
                orca_core::build::BuildStatus::Cancelled,
                None,
                Some("Cancelled by user".to_string()),
            )
            .await;
            Ok((StatusCode::OK, Json(serde_json::json!({ "cancelled": true }))))
        }
        None => Ok((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "cancelled": false, "reason": "build task not found (already finished?)" })),
        )),
    }
}

#[derive(Deserialize)]
struct BuildFromUrlRequest {
    source_url: String,
    #[serde(default)]
    tag: Option<String>,
}

async fn build_from_url_endpoint(
    State(state): State<Arc<AppState>>,
    Json(body): Json<BuildFromUrlRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let url = body.source_url.clone();
    let tag = body.tag.clone().unwrap_or_default();

    // Validate URL: must be http(s), must not target a private/loopback/
    // metadata-service address (basic SSRF guardrails). Reject URLs whose
    // scheme-free start looks like a git option (e.g. `--upload-pack=...`).
    if url.starts_with('-') {
        return Err(ApiError(anyhow::anyhow!("URL must not start with '-'")));
    }
    let parsed = reqwest::Url::parse(&url).map_err(|e| ApiError(anyhow::anyhow!("Invalid source URL: {e}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(ApiError(anyhow::anyhow!(
                "Unsupported URL scheme '{other}': only http/https are allowed"
            )));
        }
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ApiError(anyhow::anyhow!("URL must have a host")))?
        .to_ascii_lowercase();
    // Block well-known metadata hostnames even without DNS.
    if host == "localhost" || host == "0.0.0.0" || host == "metadata" || host == "metadata.google.internal" {
        return Err(ApiError(anyhow::anyhow!(
            "Refusing to fetch private/loopback/metadata host '{host}'"
        )));
    }
    // Resolve the host to all of its A/AAAA records and reject if any
    // resolved address is private/loopback/metadata. This closes the
    // DNS-rebinding / hostname-indirection gap where a name like
    // `internal.example.com` could silently point at 169.254.169.254.
    let port = parsed.port_or_known_default().unwrap_or(443);
    let lookup_target = format!("{host}:{port}");
    let resolved: Vec<std::net::SocketAddr> = match tokio::net::lookup_host(&lookup_target).await {
        Ok(it) => it.collect(),
        Err(e) => {
            return Err(ApiError(anyhow::anyhow!("DNS lookup failed for '{host}': {e}")));
        }
    };
    if resolved.is_empty() {
        return Err(ApiError(anyhow::anyhow!("URL host '{host}' did not resolve")));
    }
    if resolved.iter().any(|sa| is_private_or_loopback(&sa.ip())) {
        return Err(ApiError(anyhow::anyhow!(
            "Refusing to fetch '{host}' — resolves to a private/loopback/metadata address"
        )));
    }

    // Create a temp directory for the build context
    let tmp_dir = tempfile::tempdir().map_err(|e| ApiError(anyhow::anyhow!("Failed to create temp directory: {e}")))?;
    let tmp_path = tmp_dir.path().to_string_lossy().to_string();

    let is_git = url.ends_with(".git")
        || url.contains("github.com/")
        || url.contains("gitlab.com/")
        || url.contains("bitbucket.org/");

    if is_git {
        // Clone the git repo. Use `--` so the URL can never be interpreted
        // as a flag, and disable any ext-protocol handlers that could
        // exec arbitrary commands. Also disable prompting.
        let output = tokio::process::Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "/bin/true")
            .args([
                "-c",
                "protocol.ext.allow=never",
                "-c",
                "protocol.file.allow=never",
                "clone",
                "--depth",
                "1",
                "--",
                url.as_str(),
                tmp_path.as_str(),
            ])
            .output()
            .await
            .map_err(|e| ApiError(anyhow::anyhow!("Failed to run git clone. Is git installed? Error: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ApiError(anyhow::anyhow!("git clone failed: {stderr}")));
        }
    } else {
        // Download as a raw Dockerfile. Use a bounded client with a timeout
        // and a small redirect budget so a hostile server can't stall or
        // bounce us into an SSRF target.
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .map_err(|e| ApiError(anyhow::anyhow!("Failed to build HTTP client: {e}")))?;
        let resp = client
            .get(parsed)
            .send()
            .await
            .map_err(|e| ApiError(anyhow::anyhow!("Failed to download URL: {e}")))?;
        if !resp.status().is_success() {
            return Err(ApiError(anyhow::anyhow!(
                "Failed to download URL: HTTP {}",
                resp.status()
            )));
        }
        // Cap body size so a hostile server can't OOM the daemon.
        const MAX_DOCKERFILE: usize = 1_048_576; // 1 MiB
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| ApiError(anyhow::anyhow!("Failed to read response: {e}")))?;
        if bytes.len() > MAX_DOCKERFILE {
            return Err(ApiError(anyhow::anyhow!(
                "Dockerfile too large: {} bytes (max {MAX_DOCKERFILE})",
                bytes.len()
            )));
        }
        let content =
            std::str::from_utf8(&bytes).map_err(|e| ApiError(anyhow::anyhow!("Dockerfile is not valid UTF-8: {e}")))?;
        std::fs::write(tmp_dir.path().join("Dockerfile"), content)
            .map_err(|e| ApiError(anyhow::anyhow!("Failed to write Dockerfile: {e}")))?;
    }

    let record = crate::build_manager::start_build(
        &tag,
        &tmp_path,
        "Dockerfile",
        HashMap::new(),
        orca_core::build::BuildSource::Url,
    )
    .await;
    let build_id = record.id.clone();

    // Emit build started event
    let _ = state.events_tx.send(orca_core::event::Event {
        timestamp: chrono::Utc::now().to_rfc3339(),
        kind: orca_core::event::EventKind::BuildStarted {
            id: build_id.clone(),
            tag: tag.clone(),
        },
    });

    // Spawn the actual build in the background
    let rt = state.rt().await;
    let events_tx = state.events_tx.clone();

    tokio::spawn(async move {
        // Keep tmp_dir alive until build completes
        let _tmp_guard = tmp_dir;
        let context_path = tmp_path;

        match ImageManager::build(
            rt.as_ref(),
            &context_path,
            Some("Dockerfile"),
            if tag.is_empty() { None } else { Some(tag.as_str()) },
            None,
        )
        .await
        {
            Ok(mut rx) => {
                let mut had_error = false;
                let mut error_msg: Option<String> = None;
                let mut image_id: Option<String> = None;

                while let Some(progress) = rx.recv().await {
                    let line = progress.stream.trim_end();
                    if !line.is_empty() {
                        crate::build_manager::append_log(&build_id, line);
                    }
                    if let Some(ref err) = progress.error {
                        had_error = true;
                        error_msg = Some(err.clone());
                        crate::build_manager::append_log(&build_id, &format!("ERROR: {err}"));
                    }
                    if let Some(id) = progress.stream.trim().strip_prefix("Successfully built ") {
                        image_id = Some(id.trim().to_string());
                    }
                }

                let status = if had_error {
                    orca_core::build::BuildStatus::Failed
                } else {
                    orca_core::build::BuildStatus::Success
                };
                crate::build_manager::update_build(&build_id, status.clone(), image_id, error_msg).await;

                let _ = events_tx.send(orca_core::event::Event {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    kind: orca_core::event::EventKind::BuildCompleted {
                        id: build_id,
                        tag,
                        success: status == orca_core::build::BuildStatus::Success,
                    },
                });
            }
            Err(e) => {
                crate::build_manager::update_build(
                    &build_id,
                    orca_core::build::BuildStatus::Failed,
                    None,
                    Some(e.to_string()),
                )
                .await;
                let _ = events_tx.send(orca_core::event::Event {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    kind: orca_core::event::EventKind::BuildCompleted {
                        id: build_id,
                        tag,
                        success: false,
                    },
                });
            }
        }
    });

    Ok(Json(record))
}

async fn build_stats() -> Result<impl IntoResponse, ApiError> {
    let history = crate::build_manager::load_history();
    let total = history.len();
    let success_count = history
        .iter()
        .filter(|r| r.status == orca_core::build::BuildStatus::Success)
        .count();
    let failure_count = history
        .iter()
        .filter(|r| r.status == orca_core::build::BuildStatus::Failed)
        .count();

    let durations: Vec<f64> = history.iter().filter_map(|r| r.duration_secs).collect();
    let avg_duration = if durations.is_empty() {
        0.0
    } else {
        durations.iter().sum::<f64>() / durations.len() as f64
    };

    // Most built tags
    let mut tag_counts: HashMap<String, usize> = HashMap::new();
    for r in &history {
        if !r.tag.is_empty() {
            *tag_counts.entry(r.tag.clone()).or_default() += 1;
        }
    }
    let mut most_built: Vec<serde_json::Value> = tag_counts
        .clone()
        .into_iter()
        .map(|(tag, count)| serde_json::json!({ "tag": tag, "count": count }))
        .collect();
    most_built.sort_by(|a, b| {
        b.get("count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .cmp(&a.get("count").and_then(|v| v.as_u64()).unwrap_or(0))
    });
    most_built.truncate(10);

    // Builds per day (last 7 days)
    let now = chrono::Utc::now().date_naive();
    let mut builds_per_day: Vec<serde_json::Value> = Vec::new();
    for i in (0..7).rev() {
        let day = now - chrono::Duration::days(i);
        let date_str = day.format("%Y-%m-%d").to_string();
        let count = history
            .iter()
            .filter(|r| {
                chrono::DateTime::parse_from_rfc3339(&r.started_at)
                    .map(|dt| dt.date_naive() == day)
                    .unwrap_or(false)
            })
            .count();
        builds_per_day.push(serde_json::json!({ "date": date_str, "count": count }));
    }

    // Average duration by tag (top 5 tags by count)
    let mut avg_duration_by_tag: Vec<serde_json::Value> = Vec::new();
    let mut sorted_tags: Vec<(String, usize)> = tag_counts.into_iter().collect();
    sorted_tags.sort_by_key(|t| std::cmp::Reverse(t.1));
    sorted_tags.truncate(5);
    for (tag, _) in &sorted_tags {
        let tag_durations: Vec<f64> = history
            .iter()
            .filter(|r| &r.tag == tag)
            .filter_map(|r| r.duration_secs)
            .collect();
        if !tag_durations.is_empty() {
            let avg = tag_durations.iter().sum::<f64>() / tag_durations.len() as f64;
            avg_duration_by_tag.push(serde_json::json!({ "tag": tag, "avg_secs": avg }));
        }
    }

    Ok(Json(serde_json::json!({
        "total_builds": total,
        "success_count": success_count,
        "failure_count": failure_count,
        "avg_duration_secs": avg_duration,
        "most_built": most_built,
        "builds_per_day": builds_per_day,
        "avg_duration_by_tag": avg_duration_by_tag,
    })))
}

#[derive(Deserialize)]
struct CompareBuildsRequest {
    id1: String,
    id2: String,
}

async fn compare_builds(Json(req): Json<CompareBuildsRequest>) -> Result<impl IntoResponse, ApiError> {
    let history = crate::build_manager::load_history();
    let build1 = history
        .iter()
        .find(|r| r.id == req.id1)
        .ok_or_else(|| ApiError(anyhow::anyhow!("Build {} not found", req.id1)))?
        .clone();
    let build2 = history
        .iter()
        .find(|r| r.id == req.id2)
        .ok_or_else(|| ApiError(anyhow::anyhow!("Build {} not found", req.id2)))?
        .clone();

    // Diff build args
    let all_keys: std::collections::HashSet<&String> =
        build1.build_args.keys().chain(build2.build_args.keys()).collect();
    let mut args_diff: Vec<serde_json::Value> = Vec::new();
    for key in all_keys {
        let v1 = build1.build_args.get(key);
        let v2 = build2.build_args.get(key);
        if v1 != v2 {
            args_diff.push(serde_json::json!({
                "key": key,
                "value1": v1,
                "value2": v2,
            }));
        }
    }

    let dockerfile_changed = build1.dockerfile != build2.dockerfile;

    Ok(Json(serde_json::json!({
        "build1": build1,
        "build2": build2,
        "args_diff": args_diff,
        "dockerfile_changed": dockerfile_changed,
    })))
}

/// Parse build targets from an orca.yaml file in the given directory.
/// Expected format:
/// ```yaml
/// builds:
///   - name: frontend
///     context: ./frontend
///     dockerfile: Dockerfile
///     tag: myapp-frontend:dev
///     args:
///       NODE_ENV: development
/// ```
fn parse_orca_yaml_build_targets(dir: &std::path::Path) -> Option<Vec<orca_core::build::BuildTarget>> {
    let dir_str = dir.to_string_lossy().to_string();
    let targets: Vec<_> = orca_core::dev::OrcaYaml::load(dir)
        .ok()?
        .builds
        .into_iter()
        .map(|b| orca_core::build::BuildTarget {
            name: b.name,
            context: b.context,
            dockerfile: b.dockerfile,
            tag: b.tag,
            args: b.args.into_iter().collect(),
            stack_dir: dir_str.clone(),
        })
        .collect();
    if targets.is_empty() { None } else { Some(targets) }
}

/// Build targets from every orca.yaml Orca knows: compose projects it can
/// see (wherever they were started from), registered worktree projects and
/// its own stacks folder.
async fn scan_all_build_targets(state: &AppState) -> Vec<orca_core::build::BuildTarget> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(stacks_base_dir()) {
        dirs.extend(entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
    }
    if let Ok(containers) = state.rt().await.list_containers(true).await {
        dirs.extend(crate::project_config::discover(&containers).into_iter().map(|p| p.dir));
    }
    dirs.extend(state.config.lock().await.dev_projects.iter().map(|p| p.root.clone()));

    let mut seen = std::collections::HashSet::new();
    dirs.into_iter()
        .filter(|d| seen.insert(d.canonicalize().unwrap_or_else(|_| d.clone())))
        .filter_map(|d| parse_orca_yaml_build_targets(&d))
        .flatten()
        .collect()
}

/// GET /builds/targets — list all orca.yaml build targets from stack directories.
async fn list_build_targets(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let targets = scan_all_build_targets(&state).await;
    Ok(Json(targets))
}

/// POST /builds/targets/{name} — start a build using a named orca.yaml build target.
async fn start_build_from_target(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let targets = scan_all_build_targets(&state).await;
    let target = targets
        .iter()
        .find(|t| t.name == name)
        .ok_or_else(|| anyhow::anyhow!("Build target '{name}' not found in any orca.yaml"))?;

    // Resolve context path relative to the stack directory
    let stack_dir = std::path::PathBuf::from(&target.stack_dir);
    let context_path = if target.context.starts_with('/') {
        std::path::PathBuf::from(&target.context)
    } else {
        stack_dir.join(&target.context)
    };
    let context_str = context_path.to_string_lossy().to_string();

    let record = crate::build_manager::start_build(
        &target.tag,
        &context_str,
        &target.dockerfile,
        target.args.clone(),
        orca_core::build::BuildSource::Manual,
    )
    .await;
    let build_id = record.id.clone();
    let tag = target.tag.clone();

    let _ = state.events_tx.send(orca_core::event::Event {
        timestamp: chrono::Utc::now().to_rfc3339(),
        kind: orca_core::event::EventKind::BuildStarted {
            id: build_id.clone(),
            tag: tag.clone(),
        },
    });

    let rt = state.rt().await;
    let events_tx = state.events_tx.clone();
    let dockerfile = target.dockerfile.clone();
    let build_args = target.args.clone();

    tokio::spawn(async move {
        match ImageManager::build(
            rt.as_ref(),
            &context_str,
            Some(dockerfile.as_str()),
            Some(tag.as_str()),
            Some(build_args),
        )
        .await
        {
            Ok(mut rx) => {
                let mut had_error = false;
                let mut error_msg: Option<String> = None;
                let mut image_id: Option<String> = None;

                while let Some(progress) = rx.recv().await {
                    let line = progress.stream.trim_end();
                    if !line.is_empty() {
                        crate::build_manager::append_log(&build_id, line);
                    }
                    if let Some(ref err) = progress.error {
                        had_error = true;
                        error_msg = Some(err.clone());
                        crate::build_manager::append_log(&build_id, &format!("ERROR: {err}"));
                    }
                    if let Some(id) = progress.stream.trim().strip_prefix("Successfully built ") {
                        image_id = Some(id.trim().to_string());
                    }
                }

                let status = if had_error {
                    orca_core::build::BuildStatus::Failed
                } else {
                    orca_core::build::BuildStatus::Success
                };
                crate::build_manager::update_build(&build_id, status.clone(), image_id, error_msg).await;

                let _ = events_tx.send(orca_core::event::Event {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    kind: orca_core::event::EventKind::BuildCompleted {
                        id: build_id,
                        tag,
                        success: status == orca_core::build::BuildStatus::Success,
                    },
                });
            }
            Err(e) => {
                crate::build_manager::update_build(
                    &build_id,
                    orca_core::build::BuildStatus::Failed,
                    None,
                    Some(e.to_string()),
                )
                .await;
                let _ = events_tx.send(orca_core::event::Event {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    kind: orca_core::event::EventKind::BuildCompleted {
                        id: build_id,
                        tag,
                        success: false,
                    },
                });
            }
        }
    });

    Ok(Json(record))
}
