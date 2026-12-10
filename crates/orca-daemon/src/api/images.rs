//! Images: list, pull, build, tag, prune, registries and search, files, import, save and scan.

use std::collections::HashMap;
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
    routing::{delete, get, post},
};
use orca_core::image::ImageManager;
use serde::Deserialize;

use crate::state::AppState;

use super::volumes::VolumeFilesQuery;
use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Registries
        .route("/registries", get(list_registries).post(add_registry))
        .route("/registries/{server}", delete(remove_registry_handler))
        // Images
        .route("/images", get(list_images))
        .route("/images/{id}", get(inspect_image))
        .route("/images/{id}", delete(remove_image))
        .route("/images/pull", post(pull_image))
        .route("/images/build", post(build_image))
        .route("/images/prune", post(prune_images))
        .route("/images/batch-delete", post(batch_delete_images))
        .route("/images/search", get(search_images))
        .route("/images/{source}/tag", post(tag_image))
        .route("/images/{id}/files", get(image_list_files))
        .route("/images/{id}/file", get(image_read_file))
        .route("/images/import", post(import_image))
        .route("/images/{id}/save", get(save_image_tar))
        .route("/images/{id}/scan", get(scan_image))
        .route("/images/{id}/history", get(image_history))
}

/// Cheap regex-free validator for image IDs and refs as routed through
/// the daemon. Matches `^[a-zA-Z0-9][a-zA-Z0-9._:/@-]{0,511}$`.
fn is_valid_image_id(s: &str) -> bool {
    if s.is_empty() || s.len() > 512 {
        return false;
    }
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '@' | '-'))
}

// --- Images ---

async fn list_images(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let images = ImageManager::list(state.rt().await.as_ref()).await?;
    Ok(Json(images))
}

async fn inspect_image(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    // Return raw Docker inspect data (includes RootFS, Config, etc.)
    let raw = state
        .rt()
        .await
        .docker
        .inspect_image(&id)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to inspect image: {e}"))?;
    Ok(Json(raw))
}

async fn image_history(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    tracing::debug!("image_history: id={id}");
    let history = state.rt().await.docker.image_history(&id).await.map_err(|e| {
        tracing::error!("image_history failed for {id}: {e}");
        anyhow::anyhow!("Failed to get image history: {e}")
    })?;
    tracing::debug!("image_history: got {} layers for {id}", history.len());
    Ok(Json(history))
}

async fn remove_image(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let rt = state.rt().await;
    ImageManager::remove(rt.as_ref(), &id, false).await?;
    rt.forget_disk();
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct RegistryAuthRequest {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct PullRequest {
    reference: String,
    #[serde(default)]
    auth: Option<RegistryAuthRequest>,
}

async fn pull_image(
    State(state): State<Arc<AppState>>,
    Json(body): Json<PullRequest>,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let mut rx = if let Some(auth) = &body.auth {
        // Explicit auth provided in request
        let registry_auth = orca_core::image::RegistryAuth {
            username: auth.username.clone(),
            password: auth.password.clone(),
            server: None,
        };
        state.rt().await.pull_with_auth(&body.reference, &registry_auth).await?
    } else {
        // Auto-lookup saved credentials for this registry
        let config = state.config.lock().await;
        if let Some(cred) = config.find_credentials(&body.reference) {
            // Refuse to proceed with an empty/broken password — previously
            // a corrupt base64 silently yielded "" which some registries
            // accept as anonymous.
            let password = cred
                .password()
                .map_err(|e| anyhow::anyhow!("Registry credential for '{}' is unusable: {e}", cred.server))?;
            let registry_auth = orca_core::image::RegistryAuth {
                username: cred.username.clone(),
                password,
                server: Some(cred.server.clone()),
            };
            drop(config);
            state.rt().await.pull_with_auth(&body.reference, &registry_auth).await?
        } else {
            drop(config);
            ImageManager::pull(state.rt().await.as_ref(), &body.reference).await?
        }
    };

    let stream = async_stream::stream! {
        while let Some(progress) = rx.recv().await {
            if let Ok(json) = serde_json::to_string(&progress) {
                yield Ok(SseEvent::default().data(json));
            }
        }
        // Signal completion
        yield Ok(SseEvent::default().event("done").data("{}"));
    };

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive")))
}

#[derive(Deserialize)]
struct BuildRequest {
    context_path: String,
    dockerfile: Option<String>,
    tag: Option<String>,
    #[serde(default)]
    build_args: Option<HashMap<String, String>>,
}

async fn build_image(
    State(state): State<Arc<AppState>>,
    Json(body): Json<BuildRequest>,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let tag = body.tag.clone().unwrap_or_default();
    let dockerfile = body.dockerfile.clone().unwrap_or_else(|| "Dockerfile".to_string());
    let build_args_map = body.build_args.clone().unwrap_or_default();

    // Create a build record
    let record = crate::build_manager::start_build(
        &tag,
        &body.context_path,
        &dockerfile,
        build_args_map,
        orca_core::build::BuildSource::Manual,
    )
    .await;
    let build_id = record.id.clone();
    let build_id2 = build_id.clone();

    // Emit build started event
    let _ = state.events_tx.send(orca_core::event::Event {
        timestamp: chrono::Utc::now().to_rfc3339(),
        kind: orca_core::event::EventKind::BuildStarted {
            id: build_id.clone(),
            tag: tag.clone(),
        },
    });

    let mut rx = ImageManager::build(
        state.rt().await.as_ref(),
        &body.context_path,
        body.dockerfile.as_deref(),
        body.tag.as_deref(),
        body.build_args,
    )
    .await?;

    let events_tx = state.events_tx.clone();
    let tag_clone = tag.clone();

    let stream = async_stream::stream! {
        let mut had_error = false;
        let mut error_msg: Option<String> = None;
        let mut image_id: Option<String> = None;

        while let Some(progress) = rx.recv().await {
            // Tee to log file
            let line = progress.stream.trim_end();
            if !line.is_empty() {
                crate::build_manager::append_log(&build_id, line);
            }
            if let Some(ref err) = progress.error {
                had_error = true;
                error_msg = Some(err.clone());
                crate::build_manager::append_log(&build_id, &format!("ERROR: {err}"));
            }
            // Try to extract image ID from stream output
            if let Some(id) = progress.stream.trim().strip_prefix("Successfully built ") {
                image_id = Some(id.trim().to_string());
            }
            if let Ok(json) = serde_json::to_string(&progress) {
                yield Ok(SseEvent::default().data(json));
            }
        }

        // Update build record
        let status = if had_error {
            orca_core::build::BuildStatus::Failed
        } else {
            orca_core::build::BuildStatus::Success
        };
        crate::build_manager::update_build(&build_id, status.clone(), image_id, error_msg).await;

        // Emit build completed event
        let _ = events_tx.send(orca_core::event::Event {
            timestamp: chrono::Utc::now().to_rfc3339(),
            kind: orca_core::event::EventKind::BuildCompleted {
                id: build_id.clone(),
                tag: tag_clone,
                success: status == orca_core::build::BuildStatus::Success,
            },
        });

        yield Ok(SseEvent::default().event("done").data(
            serde_json::json!({ "build_id": build_id }).to_string()
        ));
    };

    // Include the build_id in the first SSE event so the frontend can track it
    let init_stream = async_stream::stream! {
        yield Ok(SseEvent::default().event("build_id").data(
            serde_json::json!({ "build_id": build_id2 }).to_string()
        ));
    };

    let combined = futures::stream::select(
        Box::pin(init_stream) as std::pin::Pin<Box<dyn futures::Stream<Item = Result<SseEvent, Infallible>> + Send>>,
        Box::pin(stream),
    );

    Ok(Sse::new(combined).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive")))
}

async fn prune_images(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let rt = state.rt().await;
    let result = ImageManager::prune(rt.as_ref()).await?;
    rt.forget_disk();
    Ok(Json(result))
}

#[derive(Deserialize)]
struct BatchDeleteRequest {
    ids: Vec<String>,
    #[serde(default)]
    force: bool,
}

async fn batch_delete_images(
    State(state): State<Arc<AppState>>,
    Json(body): Json<BatchDeleteRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut deleted = Vec::new();
    let mut errors = Vec::new();

    let rt = state.rt().await;
    for id in &body.ids {
        match ImageManager::remove(rt.as_ref(), id, body.force).await {
            Ok(()) => deleted.push(id.clone()),
            Err(e) => errors.push(format!("{}: {e}", &id[..12.min(id.len())])),
        }
    }
    if !deleted.is_empty() {
        rt.forget_disk();
    }

    Ok(Json(serde_json::json!({
        "deleted": deleted,
        "errors": errors,
    })))
}

#[derive(Deserialize)]
struct TagRequest {
    repo: String,
    tag: String,
}

async fn tag_image(
    State(state): State<Arc<AppState>>,
    Path(source): Path<String>,
    Json(body): Json<TagRequest>,
) -> Result<impl IntoResponse, ApiError> {
    ImageManager::tag(state.rt().await.as_ref(), &source, &body.repo, &body.tag).await?;
    Ok(StatusCode::NO_CONTENT)
}

// --- Registries ---

async fn list_registries(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    // Never return passwords to the frontend — mask them
    let masked: Vec<serde_json::Value> = config
        .registries
        .iter()
        .map(|r| {
            serde_json::json!({
                "server": r.server,
                "name": r.name,
                "username": r.username,
            })
        })
        .collect();
    Ok(Json(masked))
}

#[derive(Deserialize)]
struct AddRegistryRequest {
    server: String,
    name: String,
    username: String,
    password: String,
}

async fn add_registry(
    State(state): State<Arc<AppState>>,
    Json(body): Json<AddRegistryRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let cred = orca_core::config::RegistryCredential::new(&body.server, &body.name, &body.username, &body.password);
    let mut config = state.config.lock().await;
    config.add_registry(cred)?;
    Ok(StatusCode::CREATED)
}

async fn remove_registry_handler(
    State(state): State<Arc<AppState>>,
    Path(server): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let decoded = urlencoding::decode(&server)
        .map(|s: std::borrow::Cow<'_, str>| s.into_owned())
        .unwrap_or(server);
    let mut config = state.config.lock().await;
    config.remove_registry(&decoded)?;
    Ok(StatusCode::NO_CONTENT)
}

// --- Image Search ---

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    #[serde(default = "default_search_limit")]
    limit: u32,
}

fn default_search_limit() -> u32 {
    20
}

async fn search_images(Query(query): Query<SearchQuery>) -> Result<impl IntoResponse, ApiError> {
    let results = orca_backend_common::search::search_docker_hub(&query.q, query.limit).await?;
    Ok(Json(results))
}

// --- Image File Browsing ---

async fn image_list_files(
    State(state): State<Arc<AppState>>,
    Path(image_id): Path<String>,
    Query(query): Query<VolumeFilesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let image_ref = resolve_image_ref(&state, &image_id).await?;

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

    let lines = run_in_image(&state.rt().await.docker, &image_ref, vec!["ls", "-la", &browse_path]).await?;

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
            // Strip symlink targets (e.g. "bin -> usr/bin")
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

async fn image_read_file(
    State(state): State<Arc<AppState>>,
    Path(image_id): Path<String>,
    Query(query): Query<VolumeFilesQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let image_ref = resolve_image_ref(&state, &image_id).await?;

    let file_path = query.path.unwrap_or_default();
    let sanitized: String = file_path
        .split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .collect::<Vec<_>>()
        .join("/");
    let full_path = format!("/{}", sanitized);

    let lines = run_in_image(&state.rt().await.docker, &image_ref, vec!["cat", &full_path]).await?;

    Ok(Json(serde_json::json!({ "content": lines.join("\n") })))
}

/// Run a command inside an image by creating a temporary container,
/// waiting for it to finish, collecting output, and cleaning up.
async fn run_in_image(docker: &bollard::Docker, image: &str, cmd: Vec<&str>) -> anyhow::Result<Vec<String>> {
    use bollard::container::{Config, CreateContainerOptions, LogsOptions, WaitContainerOptions};
    use bollard::models::ContainerWaitResponse;
    use futures::StreamExt;

    // Use /bin/sh -c to run the command, bypassing the image's entrypoint
    let shell_cmd = cmd.iter().map(|s| shell_escape(s)).collect::<Vec<_>>().join(" ");
    tracing::debug!("run_in_image: image={image}, cmd={shell_cmd}");
    let config = Config {
        image: Some(image.to_string()),
        entrypoint: Some(vec!["/bin/sh".to_string(), "-c".to_string(), shell_cmd.clone()]),
        cmd: Some(vec![]),
        ..Default::default()
    };

    let container = docker
        .create_container(None::<CreateContainerOptions<String>>, config)
        .await
        .map_err(|e| {
            tracing::error!("run_in_image: failed to create container for {image}: {e}");
            anyhow::anyhow!("Failed to create container: {e}")
        })?;

    let id = &container.id;

    docker.start_container::<String>(id, None).await.map_err(|e| {
        tracing::error!("run_in_image: failed to start container {id}: {e}");
        anyhow::anyhow!("Failed to start container: {e}")
    })?;

    // Wait for the container to finish (max 10 seconds)
    let wait_opts = WaitContainerOptions {
        condition: "not-running",
    };
    let wait_result = tokio::time::timeout(
        Duration::from_secs(10),
        docker.wait_container(id, Some(wait_opts)).next(),
    )
    .await;

    let exit_code = match wait_result {
        Ok(Some(Ok(ContainerWaitResponse { status_code, .. }))) => Some(status_code),
        _ => None,
    };

    // Collect stdout
    let stdout_opts = LogsOptions::<String> {
        stdout: true,
        stderr: false,
        ..Default::default()
    };
    let mut stdout_lines = Vec::new();
    let mut stream = docker.logs(id, Some(stdout_opts));
    while let Some(Ok(output)) = stream.next().await {
        let text = output.to_string();
        for line in text.lines() {
            if !line.is_empty() {
                stdout_lines.push(line.to_string());
            }
        }
    }

    // Collect stderr
    let stderr_opts = LogsOptions::<String> {
        stdout: false,
        stderr: true,
        ..Default::default()
    };
    let mut stderr_lines = Vec::new();
    let mut stream = docker.logs(id, Some(stderr_opts));
    while let Some(Ok(output)) = stream.next().await {
        let text = output.to_string();
        for line in text.lines() {
            if !line.is_empty() {
                stderr_lines.push(line.to_string());
            }
        }
    }

    // Clean up
    let _ = docker
        .remove_container(
            id,
            Some(bollard::container::RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await;

    // If the container exited with non-zero, return an error with stderr
    if let Some(code) = exit_code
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

/// Simple shell escaping for arguments.
fn shell_escape(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_alphanumeric() || c == '/' || c == '.' || c == '-' || c == '_')
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[derive(Deserialize)]
struct ImportImageRequest {
    path: String,
}

async fn import_image(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ImportImageRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let path = validate_user_file_path(&body.path, true)?;
    let file = tokio::fs::read(&path)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to read file: {e}"))?;
    let mut stream =
        state
            .rt()
            .await
            .docker
            .import_image(bollard::image::ImportImageOptions { quiet: false }, file.into(), None);
    use futures::StreamExt;
    let mut messages = Vec::new();
    while let Some(result) = stream.next().await {
        match result {
            Ok(info) => {
                if let Some(status) = info.status {
                    messages.push(status);
                }
            }
            Err(e) => messages.push(format!("Error: {e}")),
        }
    }
    Ok(Json(serde_json::json!({ "messages": messages })))
}

// --- Image Save (tar) ---

#[derive(Deserialize)]
struct SaveImageQuery {
    path: String,
}

async fn save_image_tar(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<SaveImageQuery>,
) -> Result<impl IntoResponse, ApiError> {
    use futures::StreamExt;
    use tokio::io::AsyncWriteExt;

    let dest = validate_user_file_path(&query.path, true)?;
    let image_ref = resolve_image_ref(&state, &id).await?;
    let docker = &state.rt().await.docker;
    let mut stream = docker.export_image(&image_ref);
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

/// Resolve an image ID to a usable reference (repo:tag or full sha).
async fn resolve_image_ref(state: &AppState, id: &str) -> anyhow::Result<String> {
    let images: Vec<orca_core::image::Image> = ImageManager::list(state.rt().await.as_ref()).await?;
    if let Some(img) = images.iter().find(|i| i.id == id || i.id.contains(id)) {
        // Prefer a repo:tag if available
        if let Some(tag) = img.repo_tags.first()
            && tag != "<none>:<none>"
        {
            return Ok(tag.clone());
        }
        Ok(img.id.clone())
    } else {
        Ok(id.to_string())
    }
}

/// Scan an image for vulnerabilities using Trivy (run as a container).
///
/// The image tarball is exported via the daemon's own Docker connection and
/// uploaded into the Trivy container, which then scans it with `--input`.
/// We deliberately do NOT mount the host's Docker socket into the Trivy
/// container: on macOS (OrbStack / Docker Desktop) the mounted socket is
/// typically not readable from inside another container, which made Trivy
/// fall through its docker → containerd → podman → remote resolvers and
/// fail on every one. Feeding the tar directly sidesteps that entirely and
/// also means Trivy never needs docker-socket privileges.
async fn scan_image(
    State(state): State<Arc<AppState>>,
    Path(image_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    use bollard::container::{
        Config, CreateContainerOptions, LogsOptions, UploadToContainerOptions, WaitContainerOptions,
    };
    use futures::StreamExt;

    tracing::info!("scan_image: starting scan for {image_id}");

    // Validate the caller-supplied id before doing anything else. An image
    // id can be a sha256 digest, a repo:tag, a repo@digest, or a short hex
    // prefix — all of which fit `^[a-zA-Z0-9][a-zA-Z0-9._:/@-]{0,511}$`.
    // Anything else (spaces, leading dashes, shell metacharacters) must be
    // rejected so the resolver can't turn a malicious string into a Trivy
    // argument.
    if !is_valid_image_id(&image_id) {
        return Err(ApiError::bad_request(format!("invalid image id: {image_id}")));
    }

    let image_ref = resolve_image_ref(&state, &image_id).await?;
    let docker = &state.rt().await.docker;

    // Export the image to a tar via the daemon's working Docker connection.
    // This is the same call `docker save` makes.
    tracing::debug!("scan_image: exporting image tar for {image_ref}");
    let mut image_tar: Vec<u8> = Vec::new();
    let mut export_stream = docker.export_image(&image_ref);
    while let Some(chunk) = export_stream.next().await {
        let bytes = chunk.map_err(|e| anyhow::anyhow!("Failed to export image tar for scan: {e}"))?;
        image_tar.extend_from_slice(&bytes);
    }
    tracing::debug!("scan_image: exported {} bytes of image tar", image_tar.len());

    // Wrap the image tar in a second tar archive so we can use
    // upload_to_container to drop it at /tmp/image.tar inside Trivy.
    let upload_tar: Vec<u8> = {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(image_tar.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        );
        header.set_cksum();
        builder
            .append_data(&mut header, "image.tar", &image_tar[..])
            .map_err(|e| anyhow::anyhow!("Failed to build upload tar: {e}"))?;
        builder
            .into_inner()
            .map_err(|e| anyhow::anyhow!("Failed to finalise upload tar: {e}"))?
    };
    // Free the intermediate copy now that we've wrapped it.
    drop(image_tar);

    // Run Trivy as a container. `--` terminates option parsing so a
    // maliciously crafted image ref that happens to look like a flag
    // (e.g. starts with `-`) can't be interpreted as a Trivy option.
    // `--input` reads the image from a tar file instead of querying
    // any container runtime.
    let config = Config {
        image: Some("ghcr.io/aquasecurity/trivy:latest".to_string()),
        cmd: Some(vec![
            "image".to_string(),
            "--format".to_string(),
            "json".to_string(),
            "--quiet".to_string(),
            "--input".to_string(),
            "/tmp/image.tar".to_string(),
        ]),
        ..Default::default()
    };

    let container = match docker
        .create_container(None::<CreateContainerOptions<String>>, config.clone())
        .await
    {
        Ok(c) => c,
        Err(e) => {
            let err_str = e.to_string();
            if err_str.contains("404") || err_str.contains("No such image") {
                // Auto-pull the Trivy image
                use bollard::image::CreateImageOptions;
                tracing::info!("scan_image: pulling ghcr.io/aquasecurity/trivy:latest...");
                let pull_opts = CreateImageOptions {
                    from_image: "ghcr.io/aquasecurity/trivy",
                    tag: "latest",
                    platform: "linux/amd64", // Trivy works best on amd64, even on Apple Silicon via emulation
                    ..Default::default()
                };
                let mut pull_stream = docker.create_image(Some(pull_opts), None, None);
                while let Some(result) = pull_stream.next().await {
                    match result {
                        Ok(info) => {
                            if let Some(status) = &info.status {
                                tracing::debug!("scan_image pull: {status}");
                            }
                        }
                        Err(e) => {
                            tracing::error!("scan_image: pull error: {e}");
                            return Err(anyhow::anyhow!("Failed to pull Trivy image: {e}").into());
                        }
                    }
                }
                tracing::info!("scan_image: pull complete, retrying container creation");

                // Retry container creation
                docker
                    .create_container(None::<CreateContainerOptions<String>>, config)
                    .await
                    .map_err(|e2| {
                        tracing::error!("scan_image: still can't create container after pull: {e2}");
                        anyhow::anyhow!("Failed to create Trivy container after pulling image: {e2}")
                    })?
            } else {
                return Err(anyhow::anyhow!("Failed to start Trivy scanner: {e}").into());
            }
        }
    };

    let container_id = container.id.clone();

    // From here on, the container exists and MUST be removed — even if any
    // of the upload/start/wait/log/parse steps fails or we panic on a bad
    // response. We run the scan in an inner async block, capture the
    // result, then force-remove the container unconditionally before
    // returning to the caller.
    let scan_result = async {
        docker
            .upload_to_container(
                &container_id,
                Some(UploadToContainerOptions {
                    path: "/tmp",
                    ..Default::default()
                }),
                upload_tar.into(),
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!("Failed to upload image tar into Trivy container: {e}")
            })?;

        docker
            .start_container::<String>(&container_id, None)
            .await
            .map_err(|e| {
                tracing::error!("scan_image: failed to start Trivy container: {e}");
                anyhow::anyhow!("Failed to start Trivy container: {e}")
            })?;

        // Trivy scans can take a while — wait up to 5 minutes
        let wait_opts = WaitContainerOptions {
            condition: "not-running",
        };
        let _ = tokio::time::timeout(
            Duration::from_secs(300),
            docker.wait_container(&container_id, Some(wait_opts)).next(),
        )
        .await;

        // Collect stdout and stderr
        let log_opts_out = LogsOptions::<String> {
            stdout: true,
            stderr: false,
            ..Default::default()
        };
        let log_opts_err = LogsOptions::<String> {
            stdout: false,
            stderr: true,
            ..Default::default()
        };

        let mut stdout = String::new();
        let mut stream = docker.logs(&container_id, Some(log_opts_out));
        while let Some(Ok(chunk)) = stream.next().await {
            stdout.push_str(&chunk.to_string());
        }

        let mut stderr = String::new();
        let mut stream = docker.logs(&container_id, Some(log_opts_err));
        while let Some(Ok(chunk)) = stream.next().await {
            stderr.push_str(&chunk.to_string());
        }

        // If no stdout, surface whatever Trivy wrote to stderr.
        if stdout.trim().is_empty() {
            let detail = if stderr.trim().is_empty() {
                "Trivy produced no output. The image tar may be corrupt or Trivy crashed before writing any output.".to_string()
            } else {
                format!("Trivy error:\n{}", stderr.trim())
            };
            return Ok::<_, anyhow::Error>(Json(serde_json::json!({
                "error": detail,
                "total": 0, "critical": 0, "high": 0, "medium": 0, "low": 0,
            })));
        }

        // Parse the Trivy JSON output
        let trivy_results: serde_json::Value = match serde_json::from_str(&stdout) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Json(serde_json::json!({
                    "error": format!("Failed to parse Trivy output: {e}\n\nRaw output (first 500 chars):\n{}", &stdout[..stdout.len().min(500)]),
                    "total": 0, "critical": 0, "high": 0, "medium": 0, "low": 0,
                })));
            }
        };

        // Count vulnerabilities by severity
        let mut critical = 0u64;
        let mut high = 0u64;
        let mut medium = 0u64;
        let mut low = 0u64;

        if let Some(results) = trivy_results.get("Results").and_then(|r| r.as_array()) {
            for result in results {
                if let Some(vulns) = result.get("Vulnerabilities").and_then(|v| v.as_array()) {
                    for vuln in vulns {
                        match vuln.get("Severity").and_then(|s| s.as_str()) {
                            Some("CRITICAL") => critical += 1,
                            Some("HIGH") => high += 1,
                            Some("MEDIUM") => medium += 1,
                            Some("LOW") | Some("UNKNOWN") => low += 1,
                            _ => low += 1,
                        }
                    }
                }
            }
        }

        let total = critical + high + medium + low;

        Ok(Json(serde_json::json!({
            "total": total,
            "critical": critical,
            "high": high,
            "medium": medium,
            "low": low,
            "results": trivy_results.get("Results").cloned().unwrap_or(serde_json::json!([])),
        })))
    }
    .await;

    // Always force-remove the Trivy container, success or failure.
    if let Err(e) = docker
        .remove_container(
            &container_id,
            Some(bollard::container::RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await
    {
        tracing::warn!("scan_image: failed to remove Trivy container {container_id}: {e}");
    }

    scan_result.map_err(Into::into)
}
