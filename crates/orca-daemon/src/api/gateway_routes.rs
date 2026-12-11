//! The gateway's API: status, routes, config, landing page, links, Traefik and suggestions. The gateway itself is `crate::gateway`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post, put},
};
use orca_core::kubernetes::K8sManager;
use orca_core::runtime::ContainerRuntime;
use serde::Deserialize;

use crate::state::AppState;

use super::stacks::{compose_ok, compose_project_name, get_stacks, resolve_stack_dir, run_stack_hooks};
use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Gateway
        .route("/gateway/status", get(gateway_status))
        .route("/gateway/start", post(gateway_start))
        .route("/gateway/stop", post(gateway_stop))
        .route("/gateway/routes", get(gateway_list_routes).post(gateway_add_route))
        .route(
            "/gateway/routes/{hostname}",
            delete(gateway_remove_route).put(gateway_update_route),
        )
        .route("/gateway/config", get(gateway_get_config).put(gateway_update_config))
        .route("/gateway/landing", get(gateway_get_landing).put(gateway_set_landing))
        .route("/gateway/route-states", get(gateway_route_states))
        .route("/gateway/app", post(gateway_app_action))
        .route("/gateway/requests", get(gateway_requests))
        .route("/gateway/port-check", get(gateway_port_check))
        .route("/ports/held-in-wsl", get(ports_held_in_wsl))
        .route("/gateway/links", get(gateway_get_links).put(gateway_update_links))
        .route("/gateway/traefik-status", get(gateway_traefik_status))
        .route("/gateway/traefik-mode", put(gateway_set_traefik_mode))
        .route("/gateway/dismiss-suggestion", post(gateway_dismiss_suggestion))
        .route("/gateway/clear-dismissed", post(gateway_clear_dismissed))
        .route("/gateway/dismissed-suggestions", get(gateway_get_dismissed))
}

/// `:8443` for an address on a port other than HTTPS's own, else nothing.
fn port_suffix(https_port: u16) -> String {
    if https_port == 443 {
        String::new()
    } else {
        format!(":{https_port}")
    }
}

// --- Gateway ---

async fn gateway_status(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    // Copy the gateway config out: holding the config lock across the
    // Docker calls below would stall every other request that needs it.
    let gw = state.config.lock().await.gateway.clone();
    let running = crate::gateway::is_running(&state).await.unwrap_or(false);
    let cid = crate::gateway::container_id(&state).await.unwrap_or(None);
    let routes_active = gw.routes.iter().filter(|r| r.enabled).count();
    let port_conflicts = if !running {
        let mut c = crate::gateway::check_port_availability(gw.http_port, gw.https_port, None, None);
        c.extend(crate::gateway::wsl_port_conflicts(gw.http_port, gw.https_port).await);
        c
    } else {
        vec![]
    };

    Ok(Json(serde_json::json!({
        "running": running,
        "container_id": cid,
        "routes_active": routes_active,
        "domain": gw.domain,
        "http_port": gw.http_port,
        "https_port": gw.https_port,
        "tls_mode": gw.tls_mode,
        "cert_expires": crate::gateway::custom_cert_expiry(&gw).map(|t| t.to_rfc3339()),
        "port_conflicts": port_conflicts,
        "stack_links": gw.stack_links,
        "traefik_mode": gw.traefik_mode,
        "label_conflicts": crate::gateway_sync::label_conflicts(),
    })))
}

async fn gateway_start(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await.clone();
    let gw = &config.gateway;

    // Check port availability before starting (warning, not blocking)
    let mut port_conflicts = crate::gateway::check_port_availability(gw.http_port, gw.https_port, None, None);
    port_conflicts.extend(crate::gateway::wsl_port_conflicts(gw.http_port, gw.https_port).await);
    if !port_conflicts.is_empty() {
        tracing::warn!("Port conflicts before gateway start: {}", port_conflicts.join(", "));
    }

    let id = crate::gateway::start(&state, gw).await.map_err(|e| {
        let msg = format!("{e:#}");
        tracing::error!("Gateway start failed: {msg}");
        anyhow::anyhow!("{msg}")
    })?;

    // Ensure network connectivity for all enabled routes
    let mut network_warnings = Vec::new();
    for route in &gw.routes {
        if route.enabled
            && let Err(e) = crate::gateway::ensure_network_connectivity(&state, &route.container_name).await
        {
            let warn = format!(
                "Failed to connect gateway to container '{}' networks: {e}",
                route.container_name
            );
            tracing::warn!("{warn}");
            network_warnings.push(warn);
        }
    }

    Ok(Json(serde_json::json!({
        "status": "started",
        "container_id": id,
        "port_conflicts": port_conflicts,
        "network_warnings": network_warnings,
    })))
}

async fn gateway_stop(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    crate::gateway::stop(&state)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to stop gateway: {e}"))?;

    Ok(Json(serde_json::json!({ "status": "stopped" })))
}

async fn gateway_list_routes(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    let routes: Vec<serde_json::Value> = config
        .gateway
        .routes
        .iter()
        .map(|r| {
            let url = format!("https://{}{}", r.hostname, port_suffix(config.gateway.https_port));
            serde_json::json!({
                "hostname": r.hostname,
                "container_name": r.container_name,
                "port": r.port,
                "enabled": r.enabled,
                "url": url,
                "path": r.path,
                "owner": r.owner,
                "presentation": r.presentation,
            })
        })
        .collect();
    Ok(Json(serde_json::json!(routes)))
}

#[derive(Deserialize)]
struct AddRouteRequest {
    hostname: String,
    container_name: String,
    port: u16,
    #[serde(default)]
    path: Option<String>,
    /// How the route appears on the landing page. `null` is treated like an
    /// absent field: a client with nothing to say may send either, and rejecting
    /// one of them turned "Expose" into a deserialization error.
    #[serde(default)]
    presentation: Option<orca_core::config::RoutePresentation>,
}

/// Landing-page text set by hand: trimmed, length-capped, empty means unset.
fn clean_presentation(mut p: orca_core::config::RoutePresentation) -> orca_core::config::RoutePresentation {
    let clean = |v: Option<String>, max: usize| {
        v.map(|t| t.trim().chars().take(max).collect::<String>())
            .filter(|t| !t.is_empty())
    };
    p.title = clean(p.title, 80);
    p.description = clean(p.description, 300);
    p.group = clean(p.group, 60);
    p.icon = clean(p.icon, 4096).filter(|u| u.starts_with("https://") || u.starts_with("data:image/"));
    p
}

/// Validate a gateway hostname as a DNS-1123 subdomain. Used before the
/// hostname is written into the TLS cert filename or Caddy config, which
/// would otherwise allow path traversal or config injection.
fn validate_gateway_hostname(hostname: &str) -> anyhow::Result<()> {
    if hostname.is_empty() || hostname.len() > 253 {
        anyhow::bail!("hostname length must be 1..=253 characters");
    }
    for label in hostname.split('.') {
        if label.is_empty() || label.len() > 63 {
            anyhow::bail!("hostname label must be 1..=63 characters");
        }
        if label.starts_with('-') || label.ends_with('-') {
            anyhow::bail!("hostname label must not start or end with '-'");
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            anyhow::bail!("hostname contains invalid characters");
        }
    }
    Ok(())
}

async fn gateway_add_route(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AddRouteRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_gateway_hostname(&req.hostname)?;
    if let Some(p) = &req.path
        && (p.contains('\n') || p.contains('\0'))
    {
        return Err(anyhow::anyhow!("path must not contain newlines or nulls").into());
    }
    let mut config = state.config.lock().await;

    // Check for duplicate hostname+path combination
    if config
        .gateway
        .routes
        .iter()
        .any(|r| r.hostname == req.hostname && r.path == req.path)
    {
        let label = match &req.path {
            Some(p) => format!("{}{}", req.hostname, p),
            None => req.hostname.clone(),
        };
        return Err(anyhow::anyhow!("Route for '{}' already exists", label).into());
    }

    let route = orca_core::config::GatewayRoute {
        hostname: req.hostname.clone(),
        container_name: req.container_name.clone(),
        port: req.port,
        enabled: true,
        path: req.path.clone(),
        owner: None,
        sleeping: false,
        websocket: false,
        presentation: clean_presentation(req.presentation.unwrap_or_default()),
    };
    config.gateway.routes.push(route);
    config
        .save()
        .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;

    let gw_config = config.gateway.clone();
    drop(config);

    // Generate TLS cert if in OrcaCa mode
    if matches!(gw_config.tls_mode, orca_core::config::GatewayTlsMode::OrcaCa)
        && let Err(e) = crate::gateway::apply_config(&state, &gw_config).await
    {
        tracing::warn!("Failed to apply gateway config after adding route: {e}");
    }

    // Ensure network connectivity
    if let Err(e) = crate::gateway::ensure_network_connectivity(&state, &req.container_name).await {
        tracing::warn!("Failed to connect gateway to container networks: {e}");
    }

    // Push updated config to Caddy if running
    if crate::gateway::is_running(&state).await.unwrap_or(false)
        && let Err(e) = crate::gateway::apply_config(&state, &gw_config).await
    {
        tracing::warn!("Failed to push updated config to Caddy: {e}");
    }

    let url = format!("https://{}{}", req.hostname, port_suffix(gw_config.https_port));
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "hostname": req.hostname,
            "container_name": req.container_name,
            "port": req.port,
            "enabled": true,
            "url": url,
            "path": req.path,
        })),
    ))
}

async fn gateway_remove_route(
    State(state): State<Arc<AppState>>,
    Path(hostname): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    if let Some(container) = config
        .gateway
        .routes
        .iter()
        .filter(|r| r.hostname == hostname)
        .find_map(crate::gateway_sync::managed_source)
    {
        return Err(ApiError::bad_request(format!(
            "{hostname} comes from {container}. Remove it there instead."
        )));
    }
    let before = config.gateway.routes.len();
    config.gateway.routes.retain(|r| r.hostname != hostname);
    if config.gateway.routes.len() == before {
        return Err(anyhow::anyhow!("Route for hostname '{}' not found", hostname).into());
    }
    config
        .save()
        .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;

    let gw_config = config.gateway.clone();
    drop(config);

    // Push updated config to Caddy if running
    if crate::gateway::is_running(&state).await.unwrap_or(false) {
        let _ = crate::gateway::apply_config(&state, &gw_config).await;
    }

    Ok(Json(serde_json::json!({ "removed": hostname })))
}

#[derive(Deserialize)]
struct UpdateRouteRequest {
    container_name: String,
    port: u16,
    enabled: bool,
    /// How the route appears on the landing page; left as is when absent.
    #[serde(default)]
    presentation: Option<orca_core::config::RoutePresentation>,
}

async fn gateway_update_route(
    State(state): State<Arc<AppState>>,
    Path(hostname): Path<String>,
    Json(req): Json<UpdateRouteRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_gateway_hostname(&hostname)?;
    let mut config = state.config.lock().await;
    let route = config
        .gateway
        .routes
        .iter_mut()
        .find(|r| r.hostname == hostname)
        .ok_or_else(|| anyhow::anyhow!("Route for hostname '{}' not found", hostname))?;

    // Routes from labels can be paused here, but their target comes from the labels.
    if let Some(source) = crate::gateway_sync::managed_source(route)
        && (route.container_name != req.container_name || route.port != req.port)
    {
        return Err(ApiError::bad_request(format!(
            "{hostname} comes from {source}. Change it there instead."
        )));
    }
    // A route from labels or orca.yaml gets its presentation from there.
    if let Some(p) = req.presentation
        && crate::gateway_sync::managed_source(route).is_none()
    {
        route.presentation = clean_presentation(p);
    }
    route.container_name = req.container_name;
    route.port = req.port;
    route.enabled = req.enabled;
    config
        .save()
        .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;

    let gw_config = config.gateway.clone();
    drop(config);

    // Push updated config to Caddy if running
    if crate::gateway::is_running(&state).await.unwrap_or(false) {
        let _ = crate::gateway::apply_config(&state, &gw_config).await;
    }

    Ok(Json(serde_json::json!({ "updated": hostname })))
}

async fn gateway_get_config(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    Ok(Json(gateway_config_json(&config.gateway)))
}

/// The gateway settings as `GET /gateway/config` shows them. The custom
/// certificate's private key never leaves the daemon: only whether one is
/// set (`custom_key_set`).
fn gateway_config_json(gw: &orca_core::config::GatewayConfig) -> serde_json::Value {
    serde_json::json!({
        "enabled": gw.enabled,
        "domain": gw.domain,
        "http_port": gw.http_port,
        "https_port": gw.https_port,
        "tls_mode": gw.tls_mode,
        "custom_cert": gw.custom_cert,
        "custom_key_set": gw.custom_key.as_deref().is_some_and(|k| !k.trim().is_empty()),
        "routes": gw.routes,
    })
}

/// The private key to keep after `PUT /gateway/config`: a request without
/// one (`null` or left out, as from a form that never saw the key) keeps
/// the saved key, an empty string removes it, anything else replaces it.
fn updated_custom_key(saved: Option<String>, requested: Option<String>) -> Option<String> {
    match requested {
        None => saved,
        Some(k) if k.trim().is_empty() => None,
        Some(k) => Some(k),
    }
}

#[derive(Deserialize)]
struct UpdateGatewayConfigRequest {
    domain: String,
    http_port: u16,
    https_port: u16,
    tls_mode: String,
    custom_cert: Option<String>,
    /// Left out or `null`: keep the saved key; see [`updated_custom_key`].
    #[serde(default)]
    custom_key: Option<String>,
}

async fn gateway_update_config(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdateGatewayConfigRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    let previous = config.gateway.clone();
    config.gateway.domain = req.domain;
    config.gateway.http_port = req.http_port;
    config.gateway.https_port = req.https_port;
    config.gateway.tls_mode = match req.tls_mode.as_str() {
        "custom" => orca_core::config::GatewayTlsMode::Custom,
        _ => orca_core::config::GatewayTlsMode::OrcaCa,
    };
    config.gateway.custom_cert = req.custom_cert;
    config.gateway.custom_key = updated_custom_key(config.gateway.custom_key.take(), req.custom_key);
    config
        .save()
        .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
    let gateway = config.gateway.clone();
    drop(config);

    // A running gateway is recreated with the new domain, ports and
    // certificates, so the change applies now.
    let running = crate::gateway::is_running(&state).await.unwrap_or(false);
    if running {
        crate::gateway::stop(&state).await?;
        if let Err(e) = crate::gateway::start(&state, &gateway).await {
            // Don't leave the gateway down: go back to the settings that worked.
            {
                let mut config = state.config.lock().await;
                config.gateway = previous.clone();
                let _ = config.save();
            }
            let restored = crate::gateway::start(&state, &previous).await.is_ok();
            crate::gateway_sync::routes_changed();
            return Err(ApiError::bad_request(format!(
                "The gateway didn't start with the new settings ({e}), so they weren't kept{}.",
                if restored {
                    " and it runs with the previous ones"
                } else {
                    ""
                }
            )));
        }
        crate::gateway_sync::routes_changed();
    }
    Ok(Json(serde_json::json!({ "saved": true, "restarted": running })))
}

/// GET /gateway/landing: the landing page's settings and address.
async fn gateway_get_landing(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    let gw = &config.gateway;
    let port = if gw.https_port == 443 {
        String::new()
    } else {
        format!(":{}", gw.https_port)
    };
    Ok(Json(serde_json::json!({
        "settings": gw.landing,
        "url": format!("https://{}{port}", gw.domain),
    })))
}

#[derive(Deserialize)]
struct RequestsQuery {
    #[serde(default)]
    limit: Option<usize>,
    /// Only failed requests.
    #[serde(default)]
    problems: bool,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    landing: bool,
}

/// GET /gateway/requests: recent requests through the gateway, newest first,
/// with why failed ones failed.
async fn gateway_requests(
    State(state): State<Arc<AppState>>,
    Query(q): Query<RequestsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let gateway = state.config.lock().await.gateway.clone();
    let filter = crate::requests::Filter {
        limit: q.limit.unwrap_or(200).clamp(1, 2000),
        problems: q.problems,
        query: q.q,
        landing: q.landing,
    };
    Ok(Json(crate::requests::recent(&state, &gateway, &filter).await))
}

/// GET /gateway/route-states: each route's group and whether it runs.
/// The project behind an address on the gateway: (its compose project,
/// folder, compose file), from the route that serves it.
async fn app_for_url(state: &AppState, url: &str) -> Result<(String, String, Option<String>), ApiError> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let path = if path.is_empty() { "/" } else { path };
    let (gateway, workspace) = {
        let cfg = state.config.lock().await;
        (cfg.gateway.clone(), cfg.workspace.clone())
    };
    let full = |h: &str| {
        if h.contains('.') {
            h.to_string()
        } else {
            format!("{h}.{}", gateway.domain)
        }
    };
    // The route that serves it, as the gateway picks it: exact hostnames
    // before patterns, the more specific pattern first, a route with a path
    // before one without, the longer path first. A path ending in `*` is a
    // prefix; any other must match exactly.
    let path_matches = |p: &str| {
        let lower = path.to_ascii_lowercase();
        match p.strip_suffix('*') {
            Some(prefix) => lower.starts_with(&prefix.to_ascii_lowercase()),
            None => lower == p.to_ascii_lowercase(),
        }
    };
    let mut candidates: Vec<&orca_core::config::GatewayRoute> = gateway
        .routes
        .iter()
        .filter(|r| r.enabled && !r.websocket)
        .filter(|r| orca_core::config::host_matches(&full(&r.hostname), &host))
        .filter(|r| r.path.as_deref().is_none_or(path_matches))
        .collect();
    candidates.sort_by_key(|r| {
        (
            r.is_pattern(),
            std::cmp::Reverse(r.hostname.replace('*', "").len()),
            r.path.is_none(),
            std::cmp::Reverse(r.path.as_deref().map_or(0, |p| p.trim_end_matches('*').len())),
        )
    });
    let route = (*candidates
        .first()
        .ok_or_else(|| ApiError::bad_request(format!("No gateway route serves {host}")))?)
    .clone();
    let stacks = get_stacks(state).await?;
    let by_dir = |dir: &std::path::Path| {
        let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        stacks.iter().find(|s| {
            s.working_dir
                .as_deref()
                .is_some_and(|w| std::path::Path::new(w).canonicalize().ok().as_deref() == Some(dir.as_path()))
        })
    };
    let owner = route.owner.clone().unwrap_or_default();
    // A workspace project: its folder, running or not.
    if let Some(rest) = owner.strip_prefix("workspace:")
        && let Some((_, key)) = rest.split_once(':')
        && let Some(ws) = &workspace
    {
        let ws_dir = std::path::PathBuf::from(&ws.path);
        let file = orca_core::workspace::WorkspaceFile::load(&ws_dir)?;
        let dir = ws.project_dir(&file, key);
        if !dir.is_dir() {
            return Err(ApiError::bad_request(format!(
                "{key} isn't set up yet: set it up on the Workspace page"
            )));
        }
        if let Some(s) = by_dir(&dir) {
            return Ok((
                s.name.clone(),
                s.working_dir.clone().unwrap_or_default(),
                s.config_file.clone(),
            ));
        }
        // Not started yet: the name its compose file gives it, else the
        // folder's, as `docker compose` names it.
        let name = match compose_project_name(state, &dir).await {
            Some(n) => n,
            None => crate::folders::project_name(&dir).map_err(|e| ApiError::bad_request(e.to_string()))?,
        };
        return Ok((name, dir.to_string_lossy().to_string(), None));
    }
    // A compose project's own orca.yaml or labels.
    for prefix in ["project:", "stack:"] {
        if let Some(name) = owner.strip_prefix(prefix) {
            let (dir, config) = resolve_stack_dir(state, name).await?;
            return Ok((name.to_string(), dir, config));
        }
    }
    // Otherwise the container it goes to, by name.
    let stack = stacks
        .iter()
        .find(|s| s.services.iter().any(|c| c.container_name == route.container_name))
        .ok_or_else(|| ApiError::bad_request(format!("No project runs {}", route.container_name)))?;
    Ok((
        stack.name.clone(),
        stack.working_dir.clone().unwrap_or_default(),
        stack.config_file.clone(),
    ))
}

/// POST /gateway/app {url, action}: start or stop the project behind an
/// address on the gateway, for the landing page's links into Orca.
async fn gateway_app_action(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> Result<impl IntoResponse, ApiError> {
    let url = body["url"]
        .as_str()
        .ok_or_else(|| ApiError::bad_request("Missing 'url'"))?;
    let (name, dir, config) = app_for_url(&state, url).await?;
    match body["action"].as_str().unwrap_or("start") {
        "start" => {
            let output = crate::stack_profiles::up(&state, &name, &dir, config.as_deref()).await?;
            compose_ok(&format!("Starting {name}"), &output)?;
            run_stack_hooks(&state, &dir, config.as_deref()).await;
        }
        "stop" => {
            let stacks = get_stacks(&state).await?;
            let stack = stacks
                .iter()
                .find(|s| s.name == name)
                .ok_or_else(|| ApiError::bad_request(format!("{name} isn't running")))?;
            for service in &stack.services {
                if service.state == orca_core::runtime::ContainerState::Running {
                    state.rt().await.stop_container(&service.container_id, 10).await?;
                }
            }
        }
        "open" => {}
        other => return Err(ApiError::bad_request(format!("Unknown action '{other}'"))),
    }
    Ok(Json(serde_json::json!({ "stack": name })))
}

async fn gateway_route_states(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let gateway = state.config.lock().await.gateway.clone();
    Ok(Json(crate::landing::route_states(&gateway)))
}

/// PUT /gateway/landing: save the landing page's settings and rewrite it.
async fn gateway_set_landing(
    State(state): State<Arc<AppState>>,
    Json(mut landing): Json<orca_core::config::LandingConfig>,
) -> Result<impl IntoResponse, ApiError> {
    let clean = |v: Option<String>| {
        v.map(|t| t.trim().chars().take(120).collect::<String>())
            .filter(|t| !t.is_empty())
    };
    landing.title = clean(landing.title);
    landing.subtitle = clean(landing.subtitle);
    if landing.links.len() > 100 {
        return Err(ApiError::bad_request("Up to 100 links"));
    }
    for l in &mut landing.links {
        l.title = l.title.trim().chars().take(80).collect();
        l.url = l.url.trim().to_string();
        l.description = clean(l.description.take());
        let web = l.url.starts_with("https://") || l.url.starts_with("http://");
        if l.title.is_empty() || !web || crate::gateway::sanitize_href(&l.url) == "#" || l.url.len() > 2000 {
            return Err(ApiError::bad_request(format!(
                "A link needs a name and an http(s) address: '{}' isn't one",
                l.url
            )));
        }
    }
    landing.web_search = landing
        .web_search
        .map(|w| w.trim().to_string())
        .filter(|w| !w.is_empty());
    if let Some(w) = &landing.web_search {
        let known = w == orca_core::config::WEB_SEARCH_OFF
            || orca_core::config::WEB_SEARCH_ENGINES.iter().any(|(id, _, _)| id == w);
        if !known && !orca_core::config::valid_search_url(w) {
            return Err(ApiError::bad_request(
                "A custom web search must be an http(s) URL with {query} where the search terms go, \
                 like https://example.com/search?q={query}",
            ));
        }
    }
    let gateway = {
        let mut config = state.config.lock().await;
        config.gateway.landing = landing;
        config
            .save()
            .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
        config.gateway.clone()
    };
    crate::landing::write(&gateway).map_err(|e| anyhow::anyhow!("Could not write the landing page: {e}"))?;
    Ok(Json(serde_json::json!({ "settings": gateway.landing })))
}

/// Windows: the ports another WSL distro listens on. They're taken for
/// Orca's engine too (every distro shares one network), and a check that
/// binds on Windows doesn't see them. Empty elsewhere.
async fn ports_held_in_wsl() -> Json<serde_json::Value> {
    #[cfg(windows)]
    let ports: Vec<u16> = orca_backend_common::wsl::ports_held_elsewhere()
        .await
        .into_iter()
        .collect();
    #[cfg(not(windows))]
    let ports: Vec<u16> = Vec::new();
    Json(serde_json::json!({ "ports": ports }))
}

async fn gateway_port_check(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    let http_port = params
        .get("http_port")
        .and_then(|v| v.parse().ok())
        .unwrap_or(config.gateway.http_port);
    let https_port = params
        .get("https_port")
        .and_then(|v| v.parse().ok())
        .unwrap_or(config.gateway.https_port);
    let current_http = if config.gateway.enabled {
        Some(config.gateway.http_port)
    } else {
        None
    };
    let current_https = if config.gateway.enabled {
        Some(config.gateway.https_port)
    } else {
        None
    };
    drop(config);
    let mut conflicts = crate::gateway::check_port_availability(http_port, https_port, current_http, current_https);
    // The running gateway's own ports are Orca's distro's, so not counted.
    conflicts.extend(crate::gateway::wsl_port_conflicts(http_port, https_port).await);
    Ok(Json(serde_json::json!({ "conflicts": conflicts })))
}

async fn gateway_get_links(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    Ok(Json(serde_json::json!(config.gateway.stack_links)))
}

async fn gateway_update_links(
    State(state): State<Arc<AppState>>,
    Json(links): Json<Vec<orca_core::config::StackLinkGroup>>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    config.gateway.stack_links = links;
    config
        .save()
        .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
    Ok(Json(serde_json::json!({ "saved": true })))
}

// --- Gateway Traefik integration ---

async fn gateway_traefik_status(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    // Snapshot the scalar fields we need out of the config lock so the
    // subsequent network I/O doesn't block other handlers that also
    // need to touch `state.config`.
    let (mode, traefik_http_port, traefik_https_port) = {
        let config = state.config.lock().await;
        (
            config.gateway.traefik_mode.clone(),
            config.gateway.traefik_http_port,
            config.gateway.traefik_https_port,
        )
    };

    // Cached for a while: the Kubernetes page polls this every few seconds.
    let (traefik_info, ingress_hostnames) = state.k8s.traefik_overview().await;
    let traefik_detected = traefik_info.is_some();

    // Check if Traefik is reachable (try hitting it)
    let traefik_reachable = if traefik_detected {
        tokio::net::TcpStream::connect(format!("127.0.0.1:{traefik_http_port}"))
            .await
            .is_ok()
    } else {
        false
    };

    let traefik_ports = traefik_info.as_ref().map(|info| {
        serde_json::json!({
            "http": info.http_port,
            "https": info.https_port,
            "type": info.service_type,
            "node_ports": info.node_ports,
        })
    });

    Ok(Json(serde_json::json!({
        "mode": mode,
        "traefik_detected": traefik_detected,
        "traefik_reachable": traefik_reachable,
        "traefik_ports": traefik_ports,
        "k8s_ingress_hostnames": ingress_hostnames,
        "traefik_http_port": traefik_http_port,
        "traefik_https_port": traefik_https_port,
    })))
}

#[derive(Deserialize)]
struct SetTraefikModeRequest {
    mode: String,
    #[serde(default)]
    traefik_http_port: Option<u16>,
    #[serde(default)]
    traefik_https_port: Option<u16>,
}

async fn gateway_set_traefik_mode(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SetTraefikModeRequest>,
) -> Result<impl IntoResponse, ApiError> {
    use orca_core::config::TraefikIntegrationMode;

    let new_mode = match req.mode.as_str() {
        "separate_ports" => TraefikIntegrationMode::SeparatePorts,
        "gateway_proxies_traefik" => TraefikIntegrationMode::GatewayProxiesTraefik,
        _ => TraefikIntegrationMode::GatewayOnly,
    };

    let http_port = req.traefik_http_port.unwrap_or(30080);
    let https_port = req.traefik_https_port.unwrap_or(30443);

    // Save to config
    {
        let mut config = state.config.lock().await;
        config.gateway.traefik_mode = new_mode.clone();
        config.gateway.traefik_http_port = http_port;
        config.gateway.traefik_https_port = https_port;
        config
            .save()
            .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
    }

    // Patch Traefik service if K8s is running
    let k8s = &state.k8s;
    let k8s_running = k8s.status().await.map(|s| s.running).unwrap_or(false);
    if k8s_running && let Err(e) = k8s.patch_traefik_ports(&req.mode, http_port, https_port).await {
        tracing::warn!("Failed to patch Traefik service: {e}");
    }

    // Rebuild Caddy config if gateway is running
    let running = crate::gateway::is_running(&state).await.unwrap_or(false);
    if running {
        let config = state.config.lock().await;
        let k8s_routes = if new_mode == TraefikIntegrationMode::GatewayProxiesTraefik {
            build_k8s_proxy_routes(k8s, http_port).await
        } else {
            vec![]
        };
        if let Err(e) = crate::gateway::push_caddy_config_with_k8s(&state, &config.gateway, &k8s_routes).await {
            tracing::warn!("Failed to rebuild Caddy config: {e}");
        }
    }

    Ok(Json(serde_json::json!({ "mode": req.mode })))
}

/// Build K8s proxy route entries for Caddy when in gateway_proxies_traefik mode.
pub(crate) async fn build_k8s_proxy_routes(
    k8s: &orca_backend_common::k8s::K3sManager,
    traefik_http_port: u16,
) -> Vec<(String, String)> {
    let upstream = format!("{}:{}", crate::gateway::traefik_upstream_host(), traefik_http_port);
    k8s.list_all_ingress_hostnames()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|entry| (entry.hostname, upstream.clone()))
        .collect()
}

// --- Gateway dismissed suggestions ---

#[derive(Deserialize)]
struct DismissSuggestionRequest {
    key: String,
}

async fn gateway_dismiss_suggestion(
    State(state): State<Arc<AppState>>,
    Json(req): Json<DismissSuggestionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    if !config.gateway.dismissed_suggestions.contains(&req.key) {
        config.gateway.dismissed_suggestions.push(req.key);
    }
    config
        .save()
        .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
    Ok(Json(serde_json::json!({ "dismissed": true })))
}

async fn gateway_clear_dismissed(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    config.gateway.dismissed_suggestions.clear();
    config
        .save()
        .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
    Ok(Json(serde_json::json!({ "cleared": true })))
}

async fn gateway_get_dismissed(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    Ok(Json(
        serde_json::json!({ "dismissed": config.gateway.dismissed_suggestions }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Expose" failed with `presentation: invalid type: null, expected struct
    /// RoutePresentation`: the Tauri command turned an absent presentation into
    /// `Value::Null`, and a struct field with `#[serde(default)]` accepts a
    /// missing key but not an explicit null.
    #[test]
    fn add_route_takes_presentation_as_null_absent_or_an_object() {
        let body = |extra: &str| format!(r#"{{"hostname":"a.localhost","container_name":"web","port":8080{extra}}}"#);

        let req: AddRouteRequest = serde_json::from_str(&body(r#","presentation":null"#)).expect("null presentation");
        assert!(req.presentation.is_none());

        let req: AddRouteRequest = serde_json::from_str(&body("")).expect("absent presentation");
        assert!(req.presentation.is_none());

        let req: AddRouteRequest =
            serde_json::from_str(&body(r#","presentation":{"title":"T"}"#)).expect("object presentation");
        assert_eq!(req.presentation.unwrap().title.as_deref(), Some("T"));

        // Why the field cannot stay `RoutePresentation`: that type rejects null
        // outright, and `#[serde(default)]` only covers a key that is missing.
        assert!(
            serde_json::from_str::<orca_core::config::RoutePresentation>("null").is_err(),
            "if this ever succeeds, the Option wrapper is no longer needed"
        );
    }

    #[test]
    fn gateway_config_never_shows_the_private_key() {
        let gw = orca_core::config::GatewayConfig {
            custom_cert: Some("CERT".into()),
            custom_key: Some("-----BEGIN PRIVATE KEY-----secret".into()),
            ..Default::default()
        };
        let json = gateway_config_json(&gw);
        assert!(json.get("custom_key").is_none());
        assert!(!json.to_string().contains("secret"));
        assert_eq!(json["custom_key_set"], true);
        assert_eq!(json["custom_cert"], "CERT");
        let none = gateway_config_json(&Default::default());
        assert_eq!(none["custom_key_set"], false);
    }

    #[test]
    fn saving_gateway_settings_without_a_key_keeps_the_saved_one() {
        let saved = || Some("KEY".to_string());
        assert_eq!(updated_custom_key(saved(), None), saved());
        assert_eq!(updated_custom_key(saved(), Some("NEW".into())), Some("NEW".into()));
        assert_eq!(updated_custom_key(saved(), Some("  ".into())), None);
        assert_eq!(updated_custom_key(None, None), None);
    }
}
