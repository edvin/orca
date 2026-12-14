//! Tauri commands — callable from the frontend via `invoke()`.
//! These proxy to the Orca daemon's HTTP API.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use serde::Deserialize;
use tauri::Manager;

use crate::daemon;

/// A rustls certificate verifier that accepts any certificate. Used ONLY
/// when the user has explicitly opted a remote host into "skip TLS verify"
/// (e.g. self-signed-cert lab setups).
#[derive(Debug)]
struct DangerousNoopCertVerifier {
    supported: rustls::crypto::WebPkiSupportedAlgorithms,
}

/// The ring crypto provider. rustls 0.23.42+ deprecates it because it lacks
/// post-quantum key exchange; moving to aws-lc-rs is its own change.
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

impl DangerousNoopCertVerifier {
    fn new() -> Self {
        // Use the ring provider's algorithm list; installing a process-wide
        // CryptoProvider is not required as long as we build a ClientConfig
        // that carries its own provider via `builder_with_provider`.
        let provider = ring_provider();
        Self {
            supported: provider.signature_verification_algorithms,
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for DangerousNoopCertVerifier {
    fn verify_server_cert(
        &self,
        _end: &rustls::pki_types::CertificateDer<'_>,
        _ints: &[rustls::pki_types::CertificateDer<'_>],
        _sn: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        s: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, s, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &rustls::pki_types::CertificateDer<'_>,
        s: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, s, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// Active port-forward tunnels, keyed by "namespace/service/port".
/// Each entry holds a tokio task handle that is aborted on drop.
/// A port forward's listener task, and the local port it listens on.
struct TunnelHandle(tokio::task::JoinHandle<()>, u16);

impl Drop for TunnelHandle {
    fn drop(&mut self) {
        self.0.abort();
    }
}

static PORT_FORWARDS: OnceLock<Mutex<HashMap<String, TunnelHandle>>> = OnceLock::new();

fn port_forward_map() -> &'static Mutex<HashMap<String, TunnelHandle>> {
    PORT_FORWARDS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Active log stream subscriptions, keyed by container ID.
/// Each entry holds a tokio task handle that is aborted on unsubscribe/drop.
struct LogStreamHandle(tokio::task::JoinHandle<()>);

impl Drop for LogStreamHandle {
    fn drop(&mut self) {
        self.0.abort();
    }
}

static LOG_STREAMS: OnceLock<Mutex<HashMap<String, LogStreamHandle>>> = OnceLock::new();

fn log_stream_map() -> &'static Mutex<HashMap<String, LogStreamHandle>> {
    LOG_STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

const LOCAL_DAEMON_BASE: &str = "http://127.0.0.1:9477";

/// Rewrite `docker-desktop://` URLs to `orca://` URLs in output text.
fn rewrite_docker_desktop_urls(text: &str) -> String {
    text.replace("docker-desktop://dashboard/build/", "orca://build/")
        .replace("docker-desktop://", "orca://")
}

/// Override for the daemon URL when a remote host is selected.
/// Contains (base_url, token, tls_verify) when a remote host is active, None for local.
/// base_url is scheme://host:port — /api/v1 is always appended by daemon_url().
static DAEMON_URL_OVERRIDE: RwLock<Option<(String, String, bool)>> = RwLock::new(None);

/// Normalize a daemon URL to just scheme://host:port (strip any /api/v1 suffix).
fn normalize_daemon_url(url: &str) -> String {
    url.trim_end_matches('/')
        .trim_end_matches("/api/v1")
        .trim_end_matches('/')
        .to_string()
}

/// Returns the currently active daemon API URL (always ends with /api/v1).
fn daemon_url() -> String {
    if let Ok(guard) = DAEMON_URL_OVERRIDE.read()
        && let Some((base, _, _)) = guard.as_ref()
    {
        return format!("{}/api/v1", normalize_daemon_url(base));
    }
    format!("{LOCAL_DAEMON_BASE}/api/v1")
}

/// Returns the API token for the active host.
/// For remote hosts, returns the remote token; for local, reads from config.
fn active_api_token() -> Option<String> {
    if let Ok(guard) = DAEMON_URL_OVERRIDE.read()
        && let Some((_, token, _)) = guard.as_ref()
    {
        return Some(token.clone());
    }
    load_api_token()
}

/// Build a reqwest client with the API auth token pre-configured.
/// Uses active_api_token() which returns the remote token when a remote host is selected.
fn authed_client() -> reqwest::Client {
    authed_client_with_timeout(30)
}

/// Build an authed client with a custom timeout (in seconds).
/// Use this for long-running operations (image pull, K8s enable, AI queries, etc.)
/// Pass 0 for no timeout (useful for SSE streaming connections).
///
/// Clients are reused per timeout until the active host changes, so calls
/// share a connection pool: a fresh client per call meant a new TCP (and for
/// a remote host, TLS) connection for every poll.
fn authed_client_with_timeout(timeout_secs: u64) -> reqwest::Client {
    type Key = (u64, Option<(String, String, bool)>, Option<String>);
    static CLIENTS: OnceLock<Mutex<HashMap<u64, (Key, reqwest::Client)>>> = OnceLock::new();

    let host = DAEMON_URL_OVERRIDE.read().ok().and_then(|g| g.clone());
    // The token is part of the key: a client built before it existed (first
    // start) or before it changed must not be reused.
    let key: Key = (timeout_secs, host, active_api_token());
    let clients = CLIENTS.get_or_init(Default::default);
    if let Ok(map) = clients.lock()
        && let Some((cached_key, client)) = map.get(&timeout_secs)
        && *cached_key == key
    {
        return client.clone();
    }
    let client = build_authed_client(timeout_secs);
    if let Ok(mut map) = clients.lock() {
        map.insert(timeout_secs, (key, client.clone()));
    }
    client
}

fn build_authed_client(timeout_secs: u64) -> reqwest::Client {
    let mut builder = reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(5));

    if timeout_secs > 0 {
        builder = builder.timeout(std::time::Duration::from_secs(timeout_secs));
    }

    // Check if we should skip TLS verification for the active remote host
    if let Ok(guard) = DAEMON_URL_OVERRIDE.read()
        && let Some((_, _, tls_verify)) = guard.as_ref()
        && !tls_verify
    {
        builder = builder.danger_accept_invalid_certs(true);
    }

    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = active_api_token()
        && let Ok(val) = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
    {
        headers.insert(reqwest::header::AUTHORIZATION, val);
    }
    builder
        .default_headers(headers)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// The local daemon's API token, from Orca's config file. Read again
/// whenever the file changes, and on every call while there is none: on a
/// first start the file only exists once the daemon has written it, and the
/// GUI asks for things before that. A missing token must not stick, or every
/// request goes out unauthenticated until Orca restarts.
fn load_api_token() -> Option<String> {
    type Cached = (Option<std::time::SystemTime>, String);
    static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

    let mtime = std::fs::metadata(orca_core::config::OrcaConfig::config_path())
        .and_then(|m| m.modified())
        .ok();
    if let Ok(cache) = CACHE.lock()
        && let Some((seen, token)) = cache.as_ref()
        && *seen == mtime
    {
        return Some(token.clone());
    }
    let token = orca_core::config::OrcaConfig::load().ok()?.api_token?;
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((mtime, token.clone()));
    }
    Some(token)
}

/// What to show for a failed daemon request. Every command that calls the
/// daemon reports a non-2xx response through this, so toasts show one kind
/// of message.
async fn daemon_error(resp: reqwest::Response) -> String {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    daemon_error_text(status, &body)
}

/// The daemon's own message: the `error` field of its JSON body (never the
/// raw JSON), else the body's text, else the status (a 401 has an empty
/// body, and an empty error left pages loading forever).
fn daemon_error_text(status: reqwest::StatusCode, body: &str) -> String {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return "Orca could not sign in to its background service (401 Unauthorized). \
                Quit and reopen Orca; if this keeps happening, the API token in Orca's config may have changed."
            .to_string();
    }
    let from_json = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .filter(|e| !e.trim().is_empty());
    if let Some(msg) = from_json {
        return msg;
    }
    let body = body.trim();
    if body.is_empty() {
        format!("Request failed ({status})")
    } else {
        body.to_string()
    }
}

/// The daemon's JSON on success, its error message otherwise.
trait DaemonResponse {
    async fn daemon_json<T: serde::de::DeserializeOwned>(self) -> Result<T, String>;
}

impl DaemonResponse for reqwest::Response {
    async fn daemon_json<T: serde::de::DeserializeOwned>(self) -> Result<T, String> {
        if !self.status().is_success() {
            return Err(daemon_error(self).await);
        }
        self.json().await.map_err(|e| format!("Invalid response: {e}"))
    }
}

fn client() -> reqwest::Client {
    authed_client()
}

async fn get_json<T: for<'de> Deserialize<'de>>(path: &str) -> Result<T, String> {
    let base = daemon_url();
    let resp = client()
        .get(format!("{base}{path}"))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }

    resp.json::<T>().await.map_err(|e| format!("Invalid response: {e}"))
}

async fn post_empty(path: &str) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}{path}"))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

async fn post_json(path: &str) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}{path}"))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }

    resp.daemon_json().await
}

async fn patch_json(path: &str, body: &serde_json::Value) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .patch(format!("{base}{path}"))
        .json(body)
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }

    resp.daemon_json().await
}

async fn delete(path: &str) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .delete(format!("{base}{path}"))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

async fn get_text(path: &str) -> Result<String, String> {
    let base = daemon_url();
    let resp = client()
        .get(format!("{base}{path}"))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }

    resp.text().await.map_err(|e| format!("Invalid response: {e}"))
}

// --- Status ---

#[tauri::command]
pub async fn get_status() -> Result<serde_json::Value, String> {
    match get_json::<serde_json::Value>("/health").await {
        Ok(health) => Ok(serde_json::json!({
            "daemon_running": true,
            "daemon_version": health.get("version").and_then(|v| v.as_str()).unwrap_or("unknown"),
        })),
        Err(_) => Ok(serde_json::json!({
            "daemon_running": false,
            "daemon_version": null,
        })),
    }
}

// --- Containers ---

#[tauri::command]
pub async fn list_containers() -> Result<serde_json::Value, String> {
    get_json("/containers").await
}

#[tauri::command]
pub async fn inspect_container(id: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/containers/{}", urlencoding::encode(&id))).await
}

/// What a container's published ports speak (connects to each: on request only).
#[tauri::command]
pub async fn probe_container_ports(id: String) -> Result<serde_json::Value, String> {
    post_json(&format!("/containers/{}/probe-ports", urlencoding::encode(&id))).await
}

/// Recent requests through the gateway, newest first.
#[tauri::command]
pub async fn gateway_requests(
    limit: Option<u32>,
    problems: Option<bool>,
    q: Option<String>,
) -> Result<serde_json::Value, String> {
    let mut path = format!(
        "/gateway/requests?limit={}&problems={}",
        limit.unwrap_or(200),
        problems.unwrap_or(false)
    );
    if let Some(q) = q.filter(|q| !q.trim().is_empty()) {
        path.push_str(&format!("&q={}", urlencoding::encode(&q)));
    }
    get_json(&path).await
}

/// Each gateway route's group and whether its service runs.
#[tauri::command]
pub async fn gateway_route_states() -> Result<serde_json::Value, String> {
    get_json("/gateway/route-states").await
}

#[tauri::command]
pub async fn container_stats(id: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/containers/{}/stats", urlencoding::encode(&id))).await
}

/// A stack's orca.yaml: what Orca read and applied, or a starting file.
#[tauri::command]
pub async fn stack_orca_yaml(name: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/stacks/{}/orca-yaml", urlencoding::encode(&name))).await
}

// --- AI tools (MCP) ---------------------------------------------------------

/// The `orca` CLI that ships next to this app's executable.
fn bundled_cli() -> Result<std::path::PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let name = if cfg!(windows) { "orca.exe" } else { "orca" };
    let cli = exe.parent().map(|d| d.join(name)).ok_or("no app folder")?;
    if cli.is_file() {
        Ok(cli)
    } else {
        Err(format!("the orca command isn't next to the app ({})", cli.display()))
    }
}

/// Which AI tools are installed here, and which have Orca connected.
#[tauri::command]
pub async fn mcp_clients() -> Result<serde_json::Value, String> {
    tokio::task::spawn_blocking(|| serde_json::to_value(orca_core::mcp_clients::status()).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

/// Connect an AI tool: it runs `orca mcp`, which needs no token in its config.
#[tauri::command]
pub async fn mcp_connect(client: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let cli = orca_core::mcp_clients::install_cli(&bundled_cli()?).map_err(|e| e.to_string())?;
        orca_core::mcp_clients::connect(&client, &cli, &["mcp"]).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn mcp_disconnect(client: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || orca_core::mcp_clients::disconnect(&client).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

/// The command other MCP clients run, installed where it stays put.
#[tauri::command]
pub async fn mcp_command() -> Result<String, String> {
    tokio::task::spawn_blocking(|| {
        orca_core::mcp_clients::install_cli(&bundled_cli()?)
            .map(|p| p.display().to_string())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Keep the installed copy current after an update, when AI tools use it.
pub fn refresh_installed_cli() {
    if orca_core::mcp_clients::stable_cli_path().exists()
        && let Ok(cli) = bundled_cli()
    {
        let _ = orca_core::mcp_clients::install_cli(&cli);
    }
}

/// A stack's compose files, as Compose recorded them.
#[tauri::command]
pub async fn stack_compose_files(name: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/stacks/{}/compose-files", urlencoding::encode(&name))).await
}

/// Write one of a stack's compose files.
#[tauri::command]
pub async fn save_stack_compose_file(name: String, path: String, text: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .put(format!("{base}/stacks/{}/compose-files", urlencoding::encode(&name)))
        .json(&serde_json::json!({ "path": path, "text": text }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    resp.daemon_json().await
}

/// A stack's compose profiles: which optional services run.
#[tauri::command]
pub async fn stack_profiles(name: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/stacks/{}/profiles", urlencoding::encode(&name))).await
}

/// Remember the profiles a stack runs on this machine; with `apply`, start
/// and stop services to match when it runs.
#[tauri::command]
pub async fn set_stack_profiles(name: String, profiles: Vec<String>, apply: bool) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .put(format!("{base}/stacks/{}/profiles", urlencoding::encode(&name)))
        .json(&serde_json::json!({ "profiles": profiles, "apply": apply }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    resp.daemon_json().await
}

/// Write a stack's orca.yaml next to its compose file.
#[tauri::command]
pub async fn save_stack_orca_yaml(name: String, text: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .put(format!("{base}/stacks/{}/orca-yaml", urlencoding::encode(&name)))
        .json(&serde_json::json!({ "text": text }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.daemon_json().await
}

/// Problems in orca.yaml text.
#[tauri::command]
pub async fn validate_orca_yaml(text: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/orca-yaml/validate"))
        .json(&serde_json::json!({ "text": text }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    resp.daemon_json().await
}

/// The gateway landing page's settings and address.
#[tauri::command]
pub async fn gateway_get_landing() -> Result<serde_json::Value, String> {
    get_json("/gateway/landing").await
}

/// Save the gateway landing page's settings.
#[tauri::command]
pub async fn gateway_set_landing(settings: serde_json::Value) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .put(format!("{base}/gateway/landing"))
        .json(&settings)
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?
        .daemon_json()
        .await
}

/// Stats of all running containers in one request.
#[tauri::command]
pub async fn all_container_stats() -> Result<serde_json::Value, String> {
    get_json("/containers/stats").await
}

#[tauri::command]
pub async fn start_container(id: String) -> Result<(), String> {
    post_empty(&format!("/containers/{}/start", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn stop_container(id: String) -> Result<(), String> {
    post_empty(&format!("/containers/{}/stop", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn exec_container(
    id: String,
    command: Vec<String>,
    workdir: Option<String>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .post(format!("{base}/containers/{}/exec", urlencoding::encode(&id)))
        .json(&serde_json::json!({
            "command": command,
            "workdir": workdir,
        }))
        .send()
        .await
        .map_err(|e| format!("Exec failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn remove_container(id: String) -> Result<(), String> {
    delete(&format!("/containers/{}", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn rename_container(id: String, name: String) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/containers/{}/rename", urlencoding::encode(&id)))
        .json(&serde_json::json!({ "name": name }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn update_container(
    id: String,
    memory_limit: Option<String>,
    cpu_limit: Option<f64>,
    restart_policy: Option<String>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let mut body = serde_json::json!({});
    if let Some(mem) = memory_limit {
        body["memory_limit"] = serde_json::json!(mem);
    }
    if let Some(cpu) = cpu_limit {
        body["cpu_limit"] = serde_json::json!(cpu);
    }
    if let Some(policy) = restart_policy {
        body["restart_policy"] = serde_json::json!(policy);
    }

    let resp = client()
        .post(format!("{base}/containers/{}/update", urlencoding::encode(&id)))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("{e}"))?;

    if resp.status().is_success() {
        resp.json().await.map_err(|e| format!("{e}"))
    } else {
        Err(daemon_error(resp).await)
    }
}

// --- Container Export ---

#[tauri::command]
pub async fn export_docker_run(id: String) -> Result<String, String> {
    let resp: serde_json::Value = get_json(&format!("/containers/{}/export/run", urlencoding::encode(&id))).await?;
    resp.get("command")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "Missing command in response".to_string())
}

#[tauri::command]
pub async fn export_compose(id: String) -> Result<String, String> {
    let resp: serde_json::Value = get_json(&format!("/containers/{}/export/compose", urlencoding::encode(&id))).await?;
    resp.get("yaml")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "Missing yaml in response".to_string())
}

// --- Container Logs ---

#[tauri::command]
pub async fn container_logs(id: String, tail: Option<u32>) -> Result<Vec<String>, String> {
    let base = daemon_url();
    // Fetch logs as SSE, collect lines (non-streaming for Tauri command).
    // For follow mode we'd use Tauri events, but batch fetch is fine for initial view.
    let resp = client()
        .get(format!(
            "{base}/containers/{}/logs?follow=false&tail={}",
            urlencoding::encode(&id),
            tail.unwrap_or(500)
        ))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?
        .text()
        .await
        .map_err(|e| format!("Failed to read logs: {e}"))?;

    // Parse SSE format: lines starting with "data:" contain the log lines
    let lines: Vec<String> = resp
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|s| s.to_string())
        .collect();

    Ok(lines)
}

/// Read an SSE response body one line at a time. Each line is consumed once
/// (no re-copying of the unread remainder per line, which made the old
/// `buffer = buffer[pos + 1..].to_string()` loop quadratic in chunk size) and
/// decoded as a whole, so a multi-byte character split across two network
/// chunks isn't mangled. Invalid UTF-8 is replaced rather than ending the
/// stream — container output can be arbitrary bytes.
fn sse_lines(resp: reqwest::Response) -> tokio::io::Split<impl tokio::io::AsyncBufRead + Unpin> {
    use futures_util::TryStreamExt;
    use tokio::io::AsyncBufReadExt;
    let body = resp.bytes_stream().map_err(std::io::Error::other);
    tokio_util::io::StreamReader::new(body).split(b'\n')
}

/// Live log lines are batched into one "container-log-lines" event per
/// LOG_BATCH_INTERVAL or LOG_BATCH_MAX_LINES lines, whichever comes first.
/// One IPC event per line flooded the webview (and its JSON parser) when a
/// container logs thousands of lines per second.
const LOG_BATCH_MAX_LINES: usize = 200;
const LOG_BATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

fn emit_log_lines(app: &tauri::AppHandle, container_id: &str, lines: Vec<String>) {
    use tauri::Emitter;
    if lines.is_empty() {
        return;
    }
    let _ = app.emit(
        "container-log-lines",
        serde_json::json!({ "containerId": container_id, "lines": lines }),
    );
}

/// Subscribe to live log streaming for a container via SSE.
/// Spawns a background task that emits batched "container-log-lines" events
/// (`{ containerId, lines: string[] }`).
#[tauri::command]
pub async fn subscribe_container_logs(app: tauri::AppHandle, id: String, tail: Option<u32>) -> Result<(), String> {
    // Abort any existing subscription for this container
    {
        let mut map = log_stream_map().lock().map_err(|e| format!("Lock poisoned: {e}"))?;
        map.remove(&id);
    }

    let base = daemon_url();
    let container_id = id.clone();
    let tail_n = tail.unwrap_or(500);

    let handle = tokio::spawn(async move {
        // Use no timeout for streaming
        let stream_client = authed_client_with_timeout(0);

        let resp = match stream_client
            .get(format!(
                "{base}/containers/{}/logs?follow=true&tail={tail_n}",
                urlencoding::encode(&container_id),
            ))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                emit_log_lines(
                    &app,
                    &container_id,
                    vec![format!("Error connecting to log stream: {e}")],
                );
                return;
            }
        };

        if !resp.status().is_success() {
            let body = daemon_error(resp).await;
            emit_log_lines(&app, &container_id, vec![format!("Log stream error: {body}")]);
            return;
        }

        let mut segments = sse_lines(resp);
        let mut batch: Vec<String> = Vec::new();
        // Set when the first line of a batch arrives; the batch is flushed
        // once it passes even if no further line comes in.
        let mut flush_at: Option<tokio::time::Instant> = None;

        loop {
            // `next_segment` is cancel safe, so racing it against the flush
            // deadline never loses a partially read line.
            let next = match flush_at {
                Some(deadline) => match tokio::time::timeout_at(deadline, segments.next_segment()).await {
                    Ok(next) => next,
                    Err(_) => {
                        emit_log_lines(&app, &container_id, std::mem::take(&mut batch));
                        flush_at = None;
                        continue;
                    }
                },
                None => segments.next_segment().await,
            };
            let Ok(Some(raw)) = next else { break };
            let line = String::from_utf8_lossy(&raw);
            if let Some(data) = line.trim().strip_prefix("data:") {
                batch.push(data.to_string());
                if batch.len() >= LOG_BATCH_MAX_LINES {
                    emit_log_lines(&app, &container_id, std::mem::take(&mut batch));
                    flush_at = None;
                } else if flush_at.is_none() {
                    flush_at = Some(tokio::time::Instant::now() + LOG_BATCH_INTERVAL);
                }
            }
        }
        // Stream ended (container stopped / daemon closed it): deliver the tail.
        emit_log_lines(&app, &container_id, batch);
    });

    let mut map = log_stream_map().lock().map_err(|e| format!("Lock poisoned: {e}"))?;
    map.insert(id, LogStreamHandle(handle));

    Ok(())
}

/// Unsubscribe from live log streaming for a container.
/// Aborts the background SSE task.
#[tauri::command]
pub async fn unsubscribe_container_logs(id: String) -> Result<(), String> {
    let mut map = log_stream_map().lock().map_err(|e| format!("Lock poisoned: {e}"))?;
    map.remove(&id); // Drop aborts the task
    Ok(())
}

// --- Container Create & Run ---

// A Tauri command takes the GUI's arguments one by one.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn create_and_run_container(
    image: String,
    name: Option<String>,
    command: Option<String>,
    env: Option<Vec<String>>,
    ports: Option<Vec<String>>,
    volumes: Option<Vec<String>>,
    restart_policy: Option<String>,
    cpu_limit: Option<f64>,
    memory_limit: Option<String>,
    gpu: Option<bool>,
    network: Option<String>,
    user: Option<String>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    // Build the create request body
    let mut body = serde_json::json!({
        "image": image,
    });

    if let Some(n) = name {
        body["name"] = serde_json::json!(n);
    }
    if let Some(cmd) = command {
        // Split command string into parts
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        if !parts.is_empty() {
            body["command"] = serde_json::json!(parts);
        }
    }
    if let Some(env_vars) = env {
        // Convert KEY=value strings to a map
        let env_map: serde_json::Map<String, serde_json::Value> = env_vars
            .iter()
            .filter_map(|s| {
                let mut parts = s.splitn(2, '=');
                let key = parts.next()?.to_string();
                let val = parts.next().unwrap_or("").to_string();
                Some((key, serde_json::json!(val)))
            })
            .collect();
        body["env"] = serde_json::json!(env_map);
    }
    if let Some(port_mappings) = ports {
        // Parse host:container format
        let parsed: Vec<serde_json::Value> = port_mappings
            .iter()
            .filter_map(|s| {
                let parts: Vec<&str> = s.split(':').collect();
                if parts.len() == 2 {
                    let host_port: u16 = parts[0].parse().ok()?;
                    let container_port: u16 = parts[1].parse().ok()?;
                    Some(serde_json::json!({
                        "host_port": host_port,
                        "container_port": container_port,
                        "protocol": "tcp"
                    }))
                } else {
                    None
                }
            })
            .collect();
        body["ports"] = serde_json::json!(parsed);
    }
    if let Some(vol_mounts) = volumes {
        // Parse host:container format
        let parsed: Vec<serde_json::Value> = vol_mounts
            .iter()
            .filter_map(|s| {
                let parts: Vec<&str> = s.splitn(2, ':').collect();
                if parts.len() == 2 {
                    Some(serde_json::json!({
                        "source": parts[0],
                        "target": parts[1],
                        "read_only": false
                    }))
                } else {
                    None
                }
            })
            .collect();
        body["volumes"] = serde_json::json!(parsed);
    }
    if let Some(policy) = restart_policy {
        body["restart_policy"] = serde_json::json!(policy);
    }
    if let Some(cpu) = cpu_limit {
        body["cpu_limit"] = serde_json::json!(cpu);
    }
    if let Some(mem) = memory_limit {
        body["memory_limit"] = serde_json::json!(mem);
    }
    if gpu.unwrap_or(false) {
        body["gpu"] = serde_json::json!(true);
    }
    if let Some(net) = network
        && !net.is_empty()
    {
        body["network"] = serde_json::json!(net);
    }
    if let Some(u) = user
        && !u.is_empty()
    {
        body["user"] = serde_json::json!(u);
    }

    // Create the container
    let create_resp = client()
        .post(format!("{base}/containers"))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Failed to create container: {e}"))?;

    if !create_resp.status().is_success() {
        let err_body = daemon_error(create_resp).await;
        return Err(err_body);
    }

    let create_result: serde_json::Value = create_resp
        .json()
        .await
        .map_err(|e| format!("Invalid create response: {e}"))?;

    let container_id = create_result
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "No container ID in response".to_string())?;

    // Start the container. URL-encode the id to match the rest of this
    // file — in the wild container names can contain characters (like
    // `/`) that would otherwise create spurious extra path segments.
    post_empty(&format!("/containers/{}/start", urlencoding::encode(container_id))).await?;

    Ok(create_result)
}

// --- Registries ---

#[tauri::command]
pub async fn list_registries() -> Result<serde_json::Value, String> {
    get_json("/registries").await
}

#[tauri::command]
pub async fn add_registry(server: String, name: String, username: String, password: String) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/registries"))
        .json(&serde_json::json!({
            "server": server,
            "name": name,
            "username": username,
            "password": password,
        }))
        .send()
        .await
        .map_err(|e| format!("Failed to add registry: {e}"))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn remove_registry(server: String) -> Result<(), String> {
    let encoded = urlencoding::encode(&server);
    delete(&format!("/registries/{encoded}")).await
}

#[tauri::command]
pub async fn search_images(query: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/images/search?q={}&limit=20", urlencoding::encode(&query))).await
}

// --- Images ---

#[tauri::command]
pub async fn list_images() -> Result<serde_json::Value, String> {
    get_json("/images").await
}

#[tauri::command]
pub async fn pull_image(
    reference: String,
    username: Option<String>,
    password: Option<String>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let mut body = serde_json::json!({ "reference": reference });
    if let (Some(user), Some(pass)) = (username, password) {
        body["auth"] = serde_json::json!({
            "username": user,
            "password": pass,
        });
    }

    // Image pulls can take a long time — use extended timeout
    // Must use active_api_token() (not load_api_token()) to support remote hosts
    let pull_client = authed_client_with_timeout(600);

    let resp = pull_client
        .post(format!("{base}/images/pull"))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Pull failed: {e}"))?
        .text()
        .await
        .map_err(|e| format!("Failed to read pull response: {e}"))?;

    // Parse SSE events and return the last status
    let events: Vec<serde_json::Value> = resp
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect();

    Ok(serde_json::json!({
        "events": events,
        "success": true,
    }))
}

/// Streaming image pull — emits "pull-progress" events to the frontend as layers download.
#[tauri::command]
pub async fn pull_image_stream(
    app: tauri::AppHandle,
    reference: String,
    username: Option<String>,
    password: Option<String>,
) -> Result<(), String> {
    use tauri::Emitter;

    let base = daemon_url();
    let mut body = serde_json::json!({ "reference": reference });
    if let (Some(user), Some(pass)) = (username, password) {
        body["auth"] = serde_json::json!({ "username": user, "password": pass });
    }

    let pull_client = authed_client_with_timeout(600);

    let resp = pull_client
        .post(format!("{base}/images/pull"))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Pull failed: {e}"))?;

    if !resp.status().is_success() {
        let body = daemon_error(resp).await;
        let _ = app.emit("pull-progress", serde_json::json!({ "event": "error", "error": body }));
        return Err(body);
    }

    // Stream SSE events to frontend
    let mut segments = sse_lines(resp);
    while let Some(raw) = segments
        .next_segment()
        .await
        .map_err(|e| format!("Stream error: {e}"))?
    {
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim();

        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(data.trim()) {
                let _ = app.emit(
                    "pull-progress",
                    serde_json::json!({
                        "event": "progress",
                        "layer": event.get("layer").and_then(|v| v.as_str()).unwrap_or(""),
                        "status": event.get("status").and_then(|v| v.as_str()).unwrap_or(""),
                        "current": event.get("current").and_then(|v| v.as_u64()).unwrap_or(0),
                        "total": event.get("total").and_then(|v| v.as_u64()).unwrap_or(0),
                    }),
                );
            }
        } else if line.starts_with("event: done") {
            let _ = app.emit("pull-progress", serde_json::json!({ "event": "done" }));
        }
    }

    // Final done event
    let _ = app.emit("pull-progress", serde_json::json!({ "event": "done" }));
    Ok(())
}

#[tauri::command]
pub async fn remove_image(id: String) -> Result<(), String> {
    delete(&format!("/images/{}", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn batch_delete_images(ids: Vec<String>, force: bool) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .post(format!("{base}/images/batch-delete"))
        .json(&serde_json::json!({ "ids": ids, "force": force }))
        .send()
        .await
        .map_err(|e| format!("Batch delete failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn prune_images() -> Result<serde_json::Value, String> {
    post_json("/images/prune").await
}

#[tauri::command]
pub async fn tag_image(source: String, repo: String, tag: String) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/images/{}/tag", urlencoding::encode(&source)))
        .json(&serde_json::json!({ "repo": repo, "tag": tag }))
        .send()
        .await
        .map_err(|e| format!("Tag failed: {e}"))?;
    if !resp.status().is_success() {
        let text = daemon_error(resp).await;
        return Err(format!("Tag failed: {text}"));
    }
    Ok(())
}

#[tauri::command]
pub async fn build_image(
    context_path: String,
    dockerfile: Option<String>,
    tag: Option<String>,
    build_args: Option<HashMap<String, String>>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/images/build"))
        .json(&serde_json::json!({
            "context_path": context_path,
            "dockerfile": dockerfile,
            "tag": tag,
            "build_args": build_args,
        }))
        .send()
        .await
        .map_err(|e| format!("Build failed: {e}"))?
        .text()
        .await
        .map_err(|e| format!("Failed to read build response: {e}"))?;

    // Parse SSE build log
    let logs: Vec<String> = resp
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .filter_map(|v| {
            if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                Some(format!("ERROR: {err}"))
            } else {
                v.get("stream")
                    .and_then(|s| s.as_str())
                    .map(rewrite_docker_desktop_urls)
            }
        })
        .collect();

    let has_error = logs.iter().any(|l| l.starts_with("ERROR:"));
    Ok(serde_json::json!({
        "success": !has_error,
        "logs": logs,
    }))
}

// --- Builds ---

#[tauri::command]
pub async fn list_builds() -> Result<serde_json::Value, String> {
    get_json("/builds").await
}

#[tauri::command]
pub async fn get_build(id: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/builds/{}", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn get_build_logs(id: String) -> Result<String, String> {
    get_text(&format!("/builds/{}/logs", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn delete_build(id: String) -> Result<(), String> {
    delete(&format!("/builds/{}", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn get_build_stats() -> Result<serde_json::Value, String> {
    get_json("/builds/stats").await
}

#[tauri::command]
pub async fn build_from_url(source_url: String, tag: Option<String>) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/builds/from-url"))
        .json(&serde_json::json!({
            "source_url": source_url,
            "tag": tag,
        }))
        .send()
        .await
        .map_err(|e| format!("Build from URL failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }

    resp.daemon_json().await
}

#[tauri::command]
pub async fn compare_builds(id1: String, id2: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let body = serde_json::json!({ "id1": id1, "id2": id2 });
    let resp = client()
        .post(format!("{base}/builds/compare"))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }

    resp.daemon_json().await
}

// --- Build Targets ---

#[tauri::command]
pub async fn list_build_targets() -> Result<serde_json::Value, String> {
    get_json("/builds/targets").await
}

#[tauri::command]
pub async fn start_build_target(name: String) -> Result<serde_json::Value, String> {
    post_json(&format!("/builds/targets/{}", urlencoding::encode(&name))).await
}

// --- Volumes ---

#[tauri::command]
pub async fn list_volumes() -> Result<serde_json::Value, String> {
    get_json("/volumes").await
}

#[tauri::command]
pub async fn remove_volume(name: String) -> Result<(), String> {
    delete(&format!("/volumes/{}", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn create_volume(
    name: String,
    driver: Option<String>,
    labels: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .post(format!("{base}/volumes"))
        .json(&serde_json::json!({
            "name": name,
            "driver": driver.unwrap_or_else(|| "local".to_string()),
            "labels": labels.unwrap_or_default(),
        }))
        .send()
        .await
        .map_err(|e| format!("Failed to create volume: {e}"))?
        .daemon_json()
        .await
}

// --- Volume File Browsing ---

#[tauri::command]
pub async fn volume_list_files(name: String, path: Option<String>) -> Result<serde_json::Value, String> {
    let query = match &path {
        Some(p) => format!("?path={}", urlencoding::encode(p)),
        None => String::new(),
    };
    get_json(&format!("/volumes/{}/files{query}", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn volume_read_file(name: String, path: String) -> Result<serde_json::Value, String> {
    get_json(&format!(
        "/volumes/{}/file?path={}",
        urlencoding::encode(&name),
        urlencoding::encode(&path)
    ))
    .await
}

#[tauri::command]
pub async fn volume_containers(name: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/volumes/{}/containers", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn volume_sizes(refresh: Option<bool>) -> Result<serde_json::Value, String> {
    // Sizes come from a cached `system df` walk; `refresh` walks again.
    get_json(if refresh == Some(true) {
        "/volumes/sizes?refresh=1"
    } else {
        "/volumes/sizes"
    })
    .await
}

// --- Container File Browsing ---

#[tauri::command]
pub async fn container_list_files(id: String, path: Option<String>) -> Result<serde_json::Value, String> {
    let encoded_id = urlencoding::encode(&id);
    let path_param = path
        .map(|p| format!("?path={}", urlencoding::encode(&p)))
        .unwrap_or_default();
    get_json(&format!("/containers/{encoded_id}/files{path_param}")).await
}

#[tauri::command]
pub async fn container_read_file(id: String, path: String) -> Result<serde_json::Value, String> {
    let encoded_id = urlencoding::encode(&id);
    let encoded_path = urlencoding::encode(&path);
    get_json(&format!("/containers/{encoded_id}/file?path={encoded_path}")).await
}

// --- Container Commit ---

#[tauri::command]
pub async fn commit_container(id: String, repo: String, tag: Option<String>) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .post(format!("{base}/containers/{}/commit", urlencoding::encode(&id)))
        .json(&serde_json::json!({ "repo": repo, "tag": tag.unwrap_or_else(|| "latest".into()) }))
        .send()
        .await
        .map_err(|e| format!("{e}"))?
        .json()
        .await
        .map_err(|e| format!("{e}"))
}

// --- Images (inspect) ---

#[tauri::command]
pub async fn inspect_image(id: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/images/{}", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn image_history(id: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/images/{}/history", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn image_list_files(id: String, path: Option<String>) -> Result<serde_json::Value, String> {
    let encoded_id = urlencoding::encode(&id);
    let path_param = path
        .map(|p| format!("?path={}", urlencoding::encode(&p)))
        .unwrap_or_default();
    get_json(&format!("/images/{encoded_id}/files{path_param}")).await
}

#[tauri::command]
pub async fn image_read_file(id: String, path: String) -> Result<serde_json::Value, String> {
    let encoded_id = urlencoding::encode(&id);
    let encoded_path = urlencoding::encode(&path);
    get_json(&format!("/images/{encoded_id}/file?path={encoded_path}")).await
}

// --- Image Import ---

#[tauri::command]
pub async fn import_image(path: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .post(format!("{base}/images/import"))
        .json(&serde_json::json!({ "path": path }))
        .timeout(std::time::Duration::from_secs(300))
        .send()
        .await
        .map_err(|e| format!("{e}"))?
        .json()
        .await
        .map_err(|e| format!("{e}"))
}

// --- Container Export (tar) ---

#[tauri::command]
pub async fn export_container_tar(id: String, path: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let encoded = urlencoding::encode(&id);
    let client = authed_client_with_timeout(600);
    let resp = client
        .get(format!("{base}/containers/{encoded}/export/tar"))
        .query(&[("path", &path)])
        .send()
        .await
        .map_err(|e| format!("Export failed: {e}"))?;

    if !resp.status().is_success() {
        let body = daemon_error(resp).await;
        return Err(format!("Export failed: {body}"));
    }

    resp.daemon_json().await
}

// --- Image Save (tar) ---

#[tauri::command]
pub async fn save_image_tar(id: String, path: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let encoded = urlencoding::encode(&id);
    let client = authed_client_with_timeout(600);
    let resp = client
        .get(format!("{base}/images/{encoded}/save"))
        .query(&[("path", &path)])
        .send()
        .await
        .map_err(|e| format!("Save failed: {e}"))?;

    if !resp.status().is_success() {
        let body = daemon_error(resp).await;
        return Err(format!("Save failed: {body}"));
    }

    resp.daemon_json().await
}

// --- Image Scanning ---

#[tauri::command]
pub async fn scan_image(id: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    // Trivy scans can take a while — use a longer timeout
    let client = authed_client_with_timeout(600);

    let encoded = urlencoding::encode(&id);
    let resp = client
        .get(format!("{base}/images/{encoded}/scan"))
        .send()
        .await
        .map_err(|e| format!("Scan failed: {e}"))?;

    if !resp.status().is_success() {
        let body = daemon_error(resp).await;
        return Err(format!("Scan failed: {body}"));
    }

    resp.json().await.map_err(|e| format!("Invalid scan response: {e}"))
}

// --- Networks ---

#[tauri::command]
pub async fn list_networks() -> Result<serde_json::Value, String> {
    get_json("/networks").await
}

#[tauri::command]
pub async fn create_network(name: String, driver: Option<String>) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .post(format!("{base}/networks"))
        .json(&serde_json::json!({
            "name": name,
            "driver": driver.unwrap_or_else(|| "bridge".to_string()),
        }))
        .send()
        .await
        .map_err(|e| format!("Failed to create network: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn remove_network(name: String) -> Result<(), String> {
    delete(&format!("/networks/{}", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn network_topology() -> Result<serde_json::Value, String> {
    get_json("/networks/topology").await
}

// --- Stacks (Compose Projects) ---

#[tauri::command]
pub async fn list_stacks() -> Result<serde_json::Value, String> {
    get_json("/stacks").await
}

#[tauri::command]
pub async fn get_stack(name: String) -> Result<serde_json::Value, String> {
    get_json(&format!("/stacks/{}", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn start_stack(name: String) -> Result<(), String> {
    post_empty(&format!("/stacks/{}/start", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn stop_stack(name: String) -> Result<(), String> {
    post_empty(&format!("/stacks/{}/stop", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn restart_stack(name: String) -> Result<(), String> {
    post_empty(&format!("/stacks/{}/restart", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn compose_up(name: String) -> Result<serde_json::Value, String> {
    post_json(&format!("/stacks/{}/up", urlencoding::encode(&name))).await
}

/// Start, stop or find the project behind an address on the gateway (the
/// landing page's `orca://app?url=…` links). Returns `{stack}`.
#[tauri::command]
pub async fn gateway_app_action(url: String, action: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = authed_client_with_timeout(600)
        .post(format!("{base}/gateway/app"))
        .json(&serde_json::json!({ "url": url, "action": action }))
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.json().await.map_err(|e| format!("{e}"))
}

#[tauri::command]
pub async fn compose_deploy_path(path: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = authed_client_with_timeout(120)
        .post(format!("{base}/stacks/deploy"))
        .json(&serde_json::json!({ "path": path }))
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.json().await.map_err(|e| format!("{e}"))
}

#[tauri::command]
pub async fn validate_compose(path: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = authed_client()
        .post(format!("{base}/stacks/validate"))
        .json(&serde_json::json!({ "path": path }))
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.json().await.map_err(|e| format!("{e}"))
}

#[tauri::command]
pub async fn compose_down(name: String) -> Result<serde_json::Value, String> {
    post_json(&format!("/stacks/{}/down", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn compose_pull(name: String) -> Result<serde_json::Value, String> {
    post_json(&format!("/stacks/{}/pull", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn update_stack_env(name: String, key: String, value: String) -> Result<(), String> {
    patch_json(
        &format!("/stacks/{}/env", urlencoding::encode(&name)),
        &serde_json::json!({ "key": key, "value": value }),
    )
    .await?;
    Ok(())
}

// --- Events ---

/// Abort-on-drop wrapper for the daemon-events streaming task. Mirrors
/// `LogStreamHandle` — the bare `JoinHandle` would detach on drop, leaking
/// the task if anything replaced the slot without calling `abort()` first.
struct EventHandle(tokio::task::JoinHandle<()>);

impl Drop for EventHandle {
    fn drop(&mut self) {
        self.0.abort();
    }
}

static EVENT_SUBSCRIPTION: OnceLock<Mutex<Option<EventHandle>>> = OnceLock::new();

fn event_subscription_slot() -> &'static Mutex<Option<EventHandle>> {
    EVENT_SUBSCRIPTION.get_or_init(|| Mutex::new(None))
}

/// Subscribe to daemon events. Idempotent: repeated calls cancel the
/// previous streaming task before starting a new one, and the SSE stream
/// uses a zero-timeout client so it isn't killed after 30 s.
#[tauri::command]
pub async fn subscribe_events(app: tauri::AppHandle) -> Result<(), String> {
    let base = daemon_url();
    use tauri::Emitter;

    // SSE streams must not be time-limited — the default 30 s client would
    // abort the stream mid-session. We do NOT abort the previous handle here;
    // doing so before the new task is ready opens a window in which two
    // concurrent callers can both race past the abort, spawn two tasks, and
    // store the second into the slot while detaching the first. Instead, we
    // spawn the new task, then atomically swap it into the slot under the
    // mutex guard — the old `EventHandle` (if any) is dropped at that point,
    // and its `Drop` impl aborts the previous task deterministically.
    let resp = authed_client_with_timeout(0)
        .get(format!("{base}/events"))
        .send()
        .await
        .map_err(|e| format!("Failed to connect to event stream: {e}"))?;

    let handle = tokio::spawn(async move {
        use tokio::io::AsyncBufReadExt;
        use tokio_stream::StreamExt;

        let stream = resp.bytes_stream();
        let mapped = stream.map(|r| r.map_err(std::io::Error::other));
        let reader = tokio_util::io::StreamReader::new(mapped);
        let mut lines = reader.lines();

        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(data) = line.strip_prefix("data:")
                && let Ok(event) = serde_json::from_str::<serde_json::Value>(data)
            {
                let _ = app.emit("orca-event", &event);
            }
        }
        // Stream ended — signal so the frontend can reconnect.
        let _ = app.emit("orca-event-stream-closed", ());
    });

    // Atomic swap: installing the new EventHandle drops the old one (if any),
    // and its Drop aborts the previous task. If the lock is poisoned, the
    // EventHandle we constructed below is simply dropped here — its Drop
    // aborts the freshly spawned task rather than leaking it.
    let new_handle = EventHandle(handle);
    match event_subscription_slot().lock() {
        Ok(mut slot) => {
            // Replacing `*slot` runs Drop on the previous value under the guard.
            *slot = Some(new_handle);
            Ok(())
        }
        Err(_) => {
            drop(new_handle);
            Err("Event subscription slot poisoned".to_string())
        }
    }
}

// --- Machine ---

#[tauri::command]
pub async fn get_machine_info() -> Result<serde_json::Value, String> {
    let machines: Vec<serde_json::Value> = get_json("/machines").await?;
    machines
        .into_iter()
        .next()
        .ok_or_else(|| "No machine found".to_string())
}

// --- Kubernetes ---

#[tauri::command]
pub async fn k8s_status() -> Result<serde_json::Value, String> {
    get_json("/k8s/status").await
}

#[tauri::command]
pub async fn k8s_enable() -> Result<serde_json::Value, String> {
    let base = daemon_url();
    // K8s setup can take several minutes — use a long timeout
    let long_client = authed_client_with_timeout(600);

    long_client
        .post(format!("{base}/k8s/enable"))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn k8s_disable() -> Result<(), String> {
    post_empty("/k8s/disable").await
}

#[tauri::command]
pub async fn k8s_start() -> Result<(), String> {
    post_empty("/k8s/start").await
}

#[tauri::command]
pub async fn k8s_reset() -> Result<(), String> {
    post_empty("/k8s/reset").await
}

#[tauri::command]
pub async fn k8s_get_runtime() -> Result<serde_json::Value, String> {
    get_json("/k8s/runtime").await
}

#[tauri::command]
pub async fn k8s_set_runtime(runtime: String) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .put(format!("{base}/k8s/runtime"))
        .json(&serde_json::json!({ "runtime": runtime }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn k8s_namespaces() -> Result<serde_json::Value, String> {
    get_json("/k8s/namespaces").await
}

#[tauri::command]
pub async fn k8s_pods(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/pods/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_deployments(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/deployments/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_services(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/services/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_ingresses(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/ingresses/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_pvcs(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/pvcs/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_pvs() -> Result<serde_json::Value, String> {
    get_json("/k8s/pvs").await
}

#[tauri::command]
pub async fn k8s_delete_pod(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/pods/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_delete_pvc(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/pvcs/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_scale_deployment(namespace: String, name: String, replicas: u32) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let base = daemon_url();
    let resp = client()
        .post(format!(
            "{base}/k8s/deployments/{}/{}/scale",
            urlencoding::encode(&namespace),
            urlencoding::encode(&name)
        ))
        .json(&serde_json::json!({ "replicas": replicas }))
        .send()
        .await
        .map_err(|e| format!("Scale failed: {e}"))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn k8s_restart_deployment(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    post_empty(&format!(
        "/k8s/deployments/{}/{}/restart",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

/// Logs of the newest pod of a Job.
#[tauri::command]
pub async fn k8s_job_logs(namespace: String, name: String, tail: Option<u32>) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let tail = tail.map(|t| format!("?tail={t}")).unwrap_or_default();
    get_json(&format!(
        "/k8s/jobs/{}/{}/logs{tail}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_pod_logs(
    namespace: String,
    name: String,
    container: Option<String>,
    tail: Option<u32>,
) -> Result<Vec<String>, String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let mut query_parts = Vec::new();
    if let Some(c) = &container {
        // Encode the container name — it becomes a query-string value and
        // could otherwise splice extra parameters.
        query_parts.push(format!("container={}", urlencoding::encode(c)));
    }
    if let Some(t) = tail {
        query_parts.push(format!("tail={t}"));
    }
    let query = if query_parts.is_empty() {
        String::new()
    } else {
        format!("?{}", query_parts.join("&"))
    };

    get_json(&format!(
        "/k8s/pods/{}/{}/logs{query}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_apply_yaml(yaml: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .post(format!("{base}/k8s/apply"))
        .json(&serde_json::json!({ "yaml": yaml }))
        .send()
        .await
        .map_err(|e| format!("Apply failed: {e}"))?
        .daemon_json()
        .await
}

fn validate_k8s_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 253 {
        return Err("Invalid Kubernetes name: length".into());
    }
    if name == "." || name == ".." {
        return Err("Invalid Kubernetes name: reserved".into());
    }
    if name.starts_with('-') || name.starts_with('.') || name.ends_with('-') || name.ends_with('.') {
        return Err("Kubernetes name must not begin or end with '-' or '.'".into());
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.') {
        return Err(format!("Invalid Kubernetes name: {name}"));
    }
    Ok(())
}

const ALLOWED_K8S_KINDS: &[&str] = &[
    "pod",
    "pods",
    "service",
    "services",
    "svc",
    "deployment",
    "deployments",
    "deploy",
    "statefulset",
    "statefulsets",
    "sts",
    "daemonset",
    "daemonsets",
    "ds",
    "replicaset",
    "replicasets",
    "rs",
    "job",
    "jobs",
    "cronjob",
    "cronjobs",
    "cj",
    "configmap",
    "configmaps",
    "cm",
    "secret",
    "secrets",
    "ingress",
    "ingresses",
    "ing",
    "persistentvolumeclaim",
    "persistentvolumeclaims",
    "pvc",
    "persistentvolume",
    "persistentvolumes",
    "pv",
    "namespace",
    "namespaces",
    "ns",
    "node",
    "nodes",
    "serviceaccount",
    "serviceaccounts",
    "sa",
    "role",
    "roles",
    "rolebinding",
    "rolebindings",
    "clusterrole",
    "clusterroles",
    "clusterrolebinding",
    "clusterrolebindings",
    "networkpolicy",
    "networkpolicies",
    "netpol",
    "horizontalpodautoscaler",
    "horizontalpodautoscalers",
    "hpa",
    "endpoint",
    "endpoints",
    "ep",
    "event",
    "events",
    "ev",
    "storageclass",
    "storageclasses",
    "sc",
    "customresourcedefinition",
    "customresourcedefinitions",
    "crd",
    "crds",
];

fn validate_k8s_kind(kind: &str) -> Result<(), String> {
    if !ALLOWED_K8S_KINDS.contains(&kind.to_lowercase().as_str()) {
        return Err(format!("Invalid Kubernetes resource kind: {kind}"));
    }
    Ok(())
}

#[tauri::command]
pub async fn k8s_get_yaml(kind: String, name: String, namespace: String) -> Result<String, String> {
    validate_k8s_kind(&kind)?;
    validate_k8s_name(&name)?;
    validate_k8s_name(&namespace)?;

    let base = daemon_url();
    let resp = client()
        .get(format!(
            "{base}/k8s/yaml/{}/{}/{}",
            urlencoding::encode(&kind),
            urlencoding::encode(&namespace),
            urlencoding::encode(&name)
        ))
        .send()
        .await
        .map_err(|e| format!("Failed to get YAML: {e}"))?;

    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }

    resp.text().await.map_err(|e| format!("Failed to read response: {e}"))
}

#[tauri::command]
pub async fn k8s_events(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/events/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_create_namespace(name: String) -> Result<(), String> {
    validate_k8s_name(&name)?;
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/k8s/namespaces"))
        .json(&serde_json::json!({ "name": name }))
        .send()
        .await
        .map_err(|e| format!("Create namespace failed: {e}"))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn k8s_delete_namespace(name: String) -> Result<(), String> {
    validate_k8s_name(&name)?;
    delete(&format!("/k8s/namespaces/{}", urlencoding::encode(&name))).await
}

#[tauri::command]
pub async fn k8s_configmaps(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/configmaps/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_secrets(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/secrets/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_create_secret(
    namespace: String,
    name: String,
    data: serde_json::Value,
    secret_type: Option<String>,
) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/k8s/secrets/{}", urlencoding::encode(&namespace)))
        .json(&serde_json::json!({ "name": name, "data": data, "secret_type": secret_type }))
        .send()
        .await
        .map_err(|e| format!("Create secret failed: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn k8s_delete_secret(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/secrets/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_update_secret(namespace: String, name: String, data: serde_json::Value) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let base = daemon_url();
    let resp = client()
        .put(format!(
            "{base}/k8s/secrets/{}/{}",
            urlencoding::encode(&namespace),
            urlencoding::encode(&name)
        ))
        .json(&serde_json::json!({ "data": data }))
        .send()
        .await
        .map_err(|e| format!("Update secret failed: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn k8s_create_pvc(
    namespace: String,
    name: String,
    storage_class: String,
    size: String,
    access_modes: Vec<String>,
) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/k8s/pvcs/{}", urlencoding::encode(&namespace)))
        .json(&serde_json::json!({
            "name": name,
            "storage_class": storage_class,
            "size": size,
            "access_modes": access_modes,
        }))
        .send()
        .await
        .map_err(|e| format!("Create PVC failed: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

// --- K8s Metrics, Rollback, Helm ---

#[tauri::command]
pub async fn k8s_pod_metrics(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/metrics/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_rollout_history(namespace: String, name: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    get_json(&format!(
        "/k8s/deployments/{}/{}/history",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_rollout_undo(
    namespace: String,
    name: String,
    revision: Option<u32>,
) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let base = daemon_url();
    client()
        .post(format!(
            "{base}/k8s/deployments/{}/{}/rollback",
            urlencoding::encode(&namespace),
            urlencoding::encode(&name)
        ))
        .json(&serde_json::json!({ "revision": revision }))
        .send()
        .await
        .map_err(|e| format!("Rollback failed: {e}"))?
        .daemon_json()
        .await
}

// --- K8s DaemonSets / StatefulSets / ReplicaSets ---

#[tauri::command]
pub async fn k8s_daemonsets(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/daemonsets/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_statefulsets(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/statefulsets/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_replicasets(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/replicasets/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_scale_statefulset(namespace: String, name: String, replicas: u32) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let base = daemon_url();
    let resp = client()
        .post(format!(
            "{base}/k8s/statefulsets/{}/{}/scale",
            urlencoding::encode(&namespace),
            urlencoding::encode(&name)
        ))
        .json(&serde_json::json!({ "replicas": replicas }))
        .send()
        .await
        .map_err(|e| format!("Scale failed: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn k8s_restart_statefulset(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    post_empty(&format!(
        "/k8s/statefulsets/{}/{}/restart",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_delete_daemonset(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/daemonsets/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_delete_statefulset(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/statefulsets/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_delete_replicaset(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/replicasets/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

// --- K8s HPAs, Network Policies, Storage Classes, CRDs ---

#[tauri::command]
pub async fn k8s_hpas(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/hpas/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_create_hpa(
    namespace: String,
    name: String,
    deployment: String,
    min: i32,
    max: i32,
    cpu_target: i32,
) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    validate_k8s_name(&deployment)?;
    let base = daemon_url();
    client()
        .post(format!("{base}/k8s/hpas/{}", urlencoding::encode(&namespace)))
        .json(&serde_json::json!({
            "name": name,
            "deployment": deployment,
            "min": min,
            "max": max,
            "cpu_target": cpu_target,
        }))
        .send()
        .await
        .map_err(|e| format!("Create HPA failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn k8s_delete_hpa(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/hpas/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_network_policies(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/network-policies/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_delete_network_policy(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/network-policies/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_storage_classes() -> Result<serde_json::Value, String> {
    get_json("/k8s/storage-classes").await
}

#[tauri::command]
pub async fn k8s_crds() -> Result<serde_json::Value, String> {
    get_json("/k8s/crds").await
}

// --- K8s Jobs / CronJobs ---

#[tauri::command]
pub async fn k8s_jobs(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/jobs/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_cronjobs(namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    get_json(&format!("/k8s/cronjobs/{}", urlencoding::encode(&namespace))).await
}

#[tauri::command]
pub async fn k8s_trigger_cronjob(namespace: String, name: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let base = daemon_url();
    client()
        .post(format!(
            "{base}/k8s/cronjobs/{}/{}/trigger",
            urlencoding::encode(&namespace),
            urlencoding::encode(&name)
        ))
        .send()
        .await
        .map_err(|e| format!("Trigger failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn k8s_delete_job(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/jobs/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_delete_cronjob(namespace: String, name: String) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    delete(&format!(
        "/k8s/cronjobs/{}/{}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&name)
    ))
    .await
}

#[tauri::command]
pub async fn k8s_suspend_cronjob(namespace: String, name: String, suspend: bool) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&name)?;
    let base = daemon_url();
    client()
        .put(format!(
            "{base}/k8s/cronjobs/{}/{}/suspend",
            urlencoding::encode(&namespace),
            urlencoding::encode(&name)
        ))
        .json(&serde_json::json!({ "suspend": suspend }))
        .send()
        .await
        .map_err(|e| format!("Suspend failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn k8s_helm_list() -> Result<serde_json::Value, String> {
    get_json("/k8s/helm/releases").await
}

#[tauri::command]
pub async fn k8s_helm_uninstall(name: String, namespace: String) -> Result<serde_json::Value, String> {
    validate_k8s_name(&name)?;
    validate_k8s_name(&namespace)?;
    let base = daemon_url();
    client()
        .post(format!("{base}/k8s/helm/uninstall"))
        .json(&serde_json::json!({ "name": name, "namespace": namespace }))
        .send()
        .await
        .map_err(|e| format!("Helm uninstall failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn k8s_helm_available() -> Result<serde_json::Value, String> {
    get_json("/k8s/helm/available").await
}

fn validate_helm_chart(chart: &str) -> Result<(), String> {
    if chart.is_empty() || chart.len() > 512 {
        return Err("Invalid Helm chart: length".into());
    }
    if chart.starts_with('-') {
        return Err("Helm chart must not begin with '-'".into());
    }
    if chart.contains('\n') || chart.contains('\0') {
        return Err("Helm chart contains invalid characters".into());
    }
    // Reject path-traversal shapes: local chart paths are not a
    // supported use-case — a chart reference is either an OCI URL
    // (`oci://...`) or a `repo/chart` form. Allowing `..` or `/`-prefixed
    // inputs lets a caller pass e.g. `../../etc/passwd` into helm's
    // argv, which is both confusing and dangerous.
    if chart.contains("..") {
        return Err("Helm chart must not contain '..'".into());
    }
    if chart.starts_with('/') {
        return Err("Helm chart must not be an absolute path".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn k8s_helm_install(
    release_name: String,
    chart: String,
    namespace: String,
    set_values: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    validate_k8s_name(&release_name)?;
    validate_k8s_name(&namespace)?;
    validate_helm_chart(&chart)?;
    let base = daemon_url();
    client()
        .post(format!("{base}/k8s/helm/install"))
        .json(&serde_json::json!({
            "release_name": release_name,
            "chart": chart,
            "namespace": namespace,
            "set_values": set_values,
        }))
        .send()
        .await
        .map_err(|e| format!("Helm install failed: {e}"))?
        .daemon_json()
        .await
}

// --- K8s Port Forwarding (WebSocket tunnel) ---

#[tauri::command]
pub async fn k8s_port_forward(
    namespace: String,
    service: String,
    port: u16,
    local_port: Option<u16>,
    expose: Option<bool>,
) -> Result<serde_json::Value, String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&service)?;
    let local = local_port.unwrap_or(port);
    // Keyed by the service port, as the UI looks forwards up.
    let key = format!("{namespace}/{service}/{port}");
    let address: &str = if expose.unwrap_or(false) {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    };

    {
        let map = port_forward_map().lock().map_err(|e| format!("{e}"))?;
        if map.contains_key(&key) {
            return Ok(serde_json::json!({ "status": "already_running", "port": local }));
        }
    }

    // Build the WebSocket tunnel URL from the daemon URL
    let base_url = daemon_url();
    let token = active_api_token().unwrap_or_default();
    let ws_base = base_url.replace("https://", "wss://").replace("http://", "ws://");
    // The daemon forwards through the Kubernetes API to a pod behind the
    // service; cluster IPs and *.svc.cluster.local don't work from the host.
    let target = format!(
        "{ws_base}/k8s/port-forward/{}/{}/{port}?token={}",
        urlencoding::encode(&namespace),
        urlencoding::encode(&service),
        urlencoding::encode(&token),
    );

    let tls_verify = DAEMON_URL_OVERRIDE
        .read()
        .map(|g| g.as_ref().map(|(_, _, v)| *v).unwrap_or(true))
        .unwrap_or(true);

    // Bind local TCP listener
    let listener = tokio::net::TcpListener::bind((address, local))
        .await
        .map_err(|e| format!("Failed to bind port {local}: {e}"))?;

    let task = tokio::spawn(async move {
        loop {
            let (tcp_stream, _) = match listener.accept().await {
                Ok(conn) => conn,
                Err(_) => break,
            };
            let url = target.clone();
            let tls_v = tls_verify;
            tokio::spawn(async move {
                if let Err(e) = proxy_tcp_to_ws(tcp_stream, &url, tls_v).await {
                    tracing::warn!("Tunnel proxy error: {e}");
                }
            });
        }
    });

    port_forward_map()
        .lock()
        .map_err(|e| format!("{e}"))?
        .insert(key, TunnelHandle(task, local));

    Ok(serde_json::json!({ "status": "started", "port": local, "mode": "tunnel" }))
}

/// Proxy a single TCP connection bidirectionally through a WebSocket tunnel.
async fn proxy_tcp_to_ws(tcp_stream: tokio::net::TcpStream, ws_url: &str, tls_verify: bool) -> Result<(), String> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    // Honor the per-host tls_verify flag. When disabled (user opted in to
    // self-signed), pass a rustls config that accepts invalid certs; when
    // enabled, use the normal verifier.
    let (ws_stream, _) = if tls_verify {
        tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| format!("WebSocket connect failed: {e}"))?
    } else {
        use tokio_tungstenite::Connector;
        let config = std::sync::Arc::new(
            rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(ring_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|e| format!("rustls builder failed: {e}"))?
                .dangerous()
                .with_custom_certificate_verifier(std::sync::Arc::new(DangerousNoopCertVerifier::new()))
                .with_no_client_auth(),
        );
        tokio_tungstenite::connect_async_tls_with_config(ws_url, None, false, Some(Connector::Rustls(config)))
            .await
            .map_err(|e| format!("WebSocket connect failed: {e}"))?
    };

    let (mut ws_sender, mut ws_receiver) = ws_stream.split();
    let (mut tcp_read, mut tcp_write) = tcp_stream.into_split();

    // TCP → WebSocket
    let tcp_to_ws = tokio::spawn(async move {
        let mut buf = vec![0u8; 32768];
        loop {
            match tcp_read.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if ws_sender
                        .send(WsMessage::Binary(buf[..n].to_vec().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = ws_sender.close().await;
    });

    // WebSocket → TCP
    let ws_to_tcp = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_receiver.next().await {
            match msg {
                WsMessage::Binary(data) => {
                    if tcp_write.write_all(&data).await.is_err() {
                        break;
                    }
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
    });

    tokio::select! {
        _ = tcp_to_ws => {},
        _ = ws_to_tcp => {},
    }
    Ok(())
}

#[tauri::command]
pub async fn k8s_stop_port_forward(namespace: String, service: String, port: u16) -> Result<(), String> {
    validate_k8s_name(&namespace)?;
    validate_k8s_name(&service)?;
    let key = format!("{namespace}/{service}/{port}");
    let mut map = port_forward_map().lock().map_err(|e| format!("{e}"))?;
    map.remove(&key); // Drop triggers task.abort()
    Ok(())
}

#[tauri::command]
pub async fn k8s_list_port_forwards() -> Result<serde_json::Value, String> {
    let map = port_forward_map().lock().map_err(|e| format!("{e}"))?;
    let forwards: Vec<serde_json::Value> = map
        .iter()
        .map(|(k, h)| {
            let parts: Vec<&str> = k.split('/').collect();
            serde_json::json!({
                "namespace": parts.first().unwrap_or(&""),
                "service": parts.get(1).unwrap_or(&""),
                "port": parts.get(2).unwrap_or(&""),
                "local_port": h.1,
            })
        })
        .collect();
    Ok(serde_json::json!(forwards))
}

// --- System Health ---

#[tauri::command]
pub async fn system_health(refresh: Option<bool>) -> Result<serde_json::Value, String> {
    // The daemon reuses the engine's disk usage for minutes; `refresh` recomputes it.
    get_json(if refresh == Some(true) {
        "/system/health?refresh=1"
    } else {
        "/system/health"
    })
    .await
}

#[tauri::command]
pub async fn host_uid() -> Result<serde_json::Value, String> {
    get_json("/system/host-uid").await
}

// --- Environment ---

#[tauri::command]
pub async fn env_status() -> Result<serde_json::Value, String> {
    get_json("/environment/status").await
}

#[tauri::command]
pub async fn env_fix(action: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    // Fix actions can take minutes (install Homebrew, Lima, Docker, etc.)
    let long_client = authed_client_with_timeout(600);
    long_client
        .post(format!("{base}/environment/fix"))
        .json(&serde_json::json!({ "action": action }))
        .send()
        .await
        .map_err(|e| format!("Fix action failed: {e}"))?
        .daemon_json()
        .await
}

/// Streaming fix action — emits "env-fix-line" events via Tauri as each line arrives.
/// Returns immediately; frontend listens for events.
#[tauri::command]
pub async fn env_fix_stream(app: tauri::AppHandle, action: String) -> Result<(), String> {
    let base = daemon_url();
    use tauri::Emitter;

    // No overall timeout: recreating the VM can take longer than any fixed
    // limit, and dropping the stream makes the daemon abort the fix halfway.
    let client = authed_client_with_timeout(0);

    // Spawn the SSE reader in a background task
    tokio::spawn(async move {
        let resp = match client
            .post(format!("{base}/environment/fix-stream"))
            .json(&serde_json::json!({ "action": action }))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let _ = app.emit("env-fix-line", format!("Connection error: {e}"));
                let _ = app.emit("env-fix-done", "error");
                return;
            }
        };

        let mut segments = sse_lines(resp);

        loop {
            match segments.next_segment().await {
                Ok(None) => break,
                Ok(Some(raw)) => {
                    let line = String::from_utf8_lossy(&raw);
                    if let Some(data) = line.strip_prefix("data: ") {
                        if data == "[DONE]" {
                            let _ = app.emit("env-fix-done", "success");
                            return;
                        } else if data == "[ERROR]" {
                            let _ = app.emit("env-fix-done", "error");
                            return;
                        } else {
                            let _ = app.emit("env-fix-line", data.to_string());
                        }
                    }
                }
                Err(e) => {
                    let _ = app.emit("env-fix-line", format!("Stream error: {e}"));
                    let _ = app.emit("env-fix-done", "error");
                    return;
                }
            }
        }
        // Stream ended without [DONE]
        let _ = app.emit("env-fix-done", "success");
    });

    Ok(())
}

// --- Engine and Docker Desktop (macOS) ---

/// The engine Orca uses (`/engine`) and bringing Docker Desktop's things
/// over (`/docker-desktop/...`).
#[tauri::command]
pub async fn engine_api(
    method: String,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let route = path.split('?').next().unwrap_or(&path);
    if !(route == "/engine"
        || route == "/engine/integration"
        || route == "/docker-desktop"
        || route.starts_with("/docker-desktop/"))
        || path.contains("..")
    {
        return Err("invalid engine API path".into());
    }
    // Starting Docker Desktop waits for it; a plan sizes every volume.
    // Installing a Docker CLI for /engine/integration takes a few minutes too.
    let secs = if route == "/docker-desktop/start" || route == "/docker-desktop/plan" || route == "/engine/integration"
    {
        600
    } else {
        120
    };
    daemon_call_with_timeout(&method, &path, body, secs).await
}

// --- Templates ---

#[tauri::command]
pub async fn list_templates() -> Result<serde_json::Value, String> {
    get_json("/templates").await
}

#[tauri::command]
pub async fn refresh_templates() -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/templates/refresh"))
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    resp.json().await.map_err(|e| format!("{e}"))
}

#[tauri::command]
pub async fn deploy_template(
    id: String,
    name: Option<String>,
    ports: Option<Vec<String>>,
    env: Option<Vec<String>>,
    volumes: Option<Vec<String>>,
    compose_yaml: Option<String>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/templates/{}/deploy", urlencoding::encode(&id)))
        .json(&serde_json::json!({
            "name": name,
            "ports": ports,
            "env": env,
            "volumes": volumes,
            "compose_yaml": compose_yaml,
        }))
        .send()
        .await
        .map_err(|e| format!("Deploy failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }

    resp.daemon_json().await
}

/// Build an authed reqwest client for a specific host (does NOT use the global override).
fn client_for_host(url: &str, token: &str, tls_verify: bool, timeout_secs: u64) -> reqwest::Client {
    let mut builder = reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(5));

    if timeout_secs > 0 {
        builder = builder.timeout(std::time::Duration::from_secs(timeout_secs));
    }

    if !tls_verify {
        builder = builder.danger_accept_invalid_certs(true);
    }

    let mut headers = reqwest::header::HeaderMap::new();
    if let Ok(val) = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")) {
        headers.insert(reqwest::header::AUTHORIZATION, val);
    }
    let _ = url; // url is used by caller, not embedded in client
    builder
        .default_headers(headers)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

#[tauri::command]
pub async fn deploy_template_to_hosts(
    id: String,
    name: Option<String>,
    ports: Option<Vec<String>>,
    env: Option<Vec<String>>,
    volumes: Option<Vec<String>>,
    compose_yaml: Option<String>,
    host_ids: Vec<String>,
) -> Result<serde_json::Value, String> {
    let config = orca_core::config::OrcaConfig::load().map_err(|e| format!("{e}"))?;
    let body = serde_json::json!({
        "name": name,
        "ports": ports,
        "env": env,
        "volumes": volumes,
        "compose_yaml": compose_yaml,
    });

    let mut results: Vec<serde_json::Value> = Vec::new();

    for host_id in &host_ids {
        if host_id == "__local__" {
            // Deploy to local daemon
            let base_url = format!("{LOCAL_DAEMON_BASE}/api/v1");
            let token = load_api_token().unwrap_or_default();
            let http = client_for_host(LOCAL_DAEMON_BASE, &token, true, 120);

            // Pull image first
            let pull_result = http
                .post(format!("{base_url}/images/pull"))
                .json(&serde_json::json!({ "reference": &id }))
                .send()
                .await;
            let _pull_ok = pull_result.map(|r| r.status().is_success()).unwrap_or(false);

            let resp = http
                .post(format!("{base_url}/templates/{}/deploy", urlencoding::encode(&id)))
                .json(&body)
                .send()
                .await;
            match resp {
                Ok(r) if r.status().is_success() => {
                    let data: serde_json::Value = r.json().await.unwrap_or(serde_json::json!({}));
                    results.push(serde_json::json!({
                        "host_id": "__local__",
                        "host_name": "Local",
                        "success": true,
                        "result": data,
                    }));
                }
                Ok(r) => {
                    let msg = daemon_error(r).await;
                    results.push(serde_json::json!({
                        "host_id": "__local__",
                        "host_name": "Local",
                        "success": false,
                        "error": msg,
                    }));
                }
                Err(e) => {
                    results.push(serde_json::json!({
                        "host_id": "__local__",
                        "host_name": "Local",
                        "success": false,
                        "error": format!("{e}"),
                    }));
                }
            }
        } else {
            // Deploy to a remote host
            let host = config.remote_hosts.iter().find(|h| &h.id == host_id);
            let Some(host) = host else {
                results.push(serde_json::json!({
                    "host_id": host_id,
                    "host_name": "Unknown",
                    "success": false,
                    "error": "Host not found in config",
                }));
                continue;
            };
            let base_url = format!("{}/api/v1", normalize_daemon_url(&host.url));
            let http = client_for_host(&host.url, &host.token, host.tls_verify, 120);

            // Pull image first (best effort)
            let _pull = http
                .post(format!("{base_url}/images/pull"))
                .json(&serde_json::json!({ "reference": &id }))
                .send()
                .await;

            let resp = http
                .post(format!("{base_url}/templates/{}/deploy", urlencoding::encode(&id)))
                .json(&body)
                .send()
                .await;
            match resp {
                Ok(r) if r.status().is_success() => {
                    let data: serde_json::Value = r.json().await.unwrap_or(serde_json::json!({}));
                    results.push(serde_json::json!({
                        "host_id": host.id,
                        "host_name": host.name,
                        "success": true,
                        "result": data,
                    }));
                }
                Ok(r) => {
                    let msg = daemon_error(r).await;
                    results.push(serde_json::json!({
                        "host_id": host.id,
                        "host_name": host.name,
                        "success": false,
                        "error": msg,
                    }));
                }
                Err(e) => {
                    results.push(serde_json::json!({
                        "host_id": host.id,
                        "host_name": host.name,
                        "success": false,
                        "error": format!("{e}"),
                    }));
                }
            }
        }
    }

    let successes = results.iter().filter(|r| r["success"].as_bool() == Some(true)).count();
    let failures = results.len() - successes;
    Ok(serde_json::json!({
        "results": results,
        "total": results.len(),
        "successes": successes,
        "failures": failures,
    }))
}

#[tauri::command]
pub async fn save_user_template(template: serde_json::Value) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .post(format!("{base}/templates/user"))
        .json(&template)
        .send()
        .await
        .map_err(|e| format!("Save failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn delete_user_template(id: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .delete(format!("{base}/templates/user"))
        .query(&[("id", &id)])
        .send()
        .await
        .map_err(|e| format!("Delete failed: {e}"))?
        .daemon_json()
        .await
}

// --- AI Assistant ---

#[tauri::command]
pub async fn ai_ask(
    query: String,
    context: Option<serde_json::Value>,
    history: Option<Vec<serde_json::Value>>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    // Validate request size
    if let Some(ref ctx) = context {
        let ctx_str = serde_json::to_string(ctx).unwrap_or_default();
        if ctx_str.len() > 100_000 {
            return Err("Context too large (max 100KB)".into());
        }
    }
    if let Some(ref hist) = history {
        if hist.len() > 100 {
            return Err("History too long (max 100 messages)".into());
        }
        let hist_str = serde_json::to_string(hist).unwrap_or_default();
        if hist_str.len() > 500_000 {
            return Err("History too large (max 500KB)".into());
        }
    }

    // AI requests can be slow — local models need time to load into memory
    let ai_client = authed_client_with_timeout(300);

    let resp = ai_client
        .post(format!("{base}/ai/ask"))
        .json(&serde_json::json!({
            "query": query,
            "context": context,
            "history": history.unwrap_or_default(),
        }))
        .send()
        .await
        .map_err(|e| format!("AI request failed: {e}"))?;

    if !resp.status().is_success() {
        let body = daemon_error(resp).await;
        return Err(format!("AI error: {body}"));
    }

    resp.daemon_json().await
}

// --- WSL2 Config (Windows) ---

#[tauri::command]
pub async fn get_wsl_config() -> Result<serde_json::Value, String> {
    let userprofile =
        std::env::var("USERPROFILE").map_err(|_| "USERPROFILE environment variable not set".to_string())?;
    let config_path = std::path::Path::new(&userprofile).join(".wslconfig");

    // Filesystem reads can block for seconds on slow disks / NFS;
    // dispatch to `spawn_blocking` so we don't park a tokio worker.
    let (memory, processors, swap) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let mut memory = String::new();
        let mut processors = String::new();
        let mut swap = String::new();

        if config_path.exists() {
            let content =
                std::fs::read_to_string(&config_path).map_err(|e| format!("Failed to read .wslconfig: {e}"))?;

            let mut in_wsl2_section = false;
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.eq_ignore_ascii_case("[wsl2]") {
                    in_wsl2_section = true;
                    continue;
                }
                if trimmed.starts_with('[') {
                    in_wsl2_section = false;
                    continue;
                }
                if in_wsl2_section && let Some((key, value)) = trimmed.split_once('=') {
                    let key = key.trim().to_lowercase();
                    let value = value.trim().to_string();
                    match key.as_str() {
                        "memory" => memory = value,
                        "processors" => processors = value,
                        "swap" => swap = value,
                        _ => {}
                    }
                }
            }
        }

        Ok((memory, processors, swap))
    })
    .await
    .map_err(|e| format!("spawn_blocking join failed: {e}"))??;

    Ok(serde_json::json!({
        "memory": memory,
        "processors": processors,
        "swap": swap,
    }))
}

fn validate_wsl_value(val: &str, allow_unit: bool) -> Result<(), String> {
    let val = val.trim();
    if val.is_empty() {
        return Ok(());
    }
    if val.contains('\n') || val.contains('\r') || val.contains('=') || val.contains('[') {
        return Err(format!("Invalid value: {val}"));
    }
    if allow_unit {
        // e.g. "4GB", "512MB", "2"
        let numeric_end = val.find(|c: char| !c.is_ascii_digit()).unwrap_or(val.len());
        if numeric_end == 0 {
            return Err(format!("Invalid value: {val}"));
        }
        let unit = &val[numeric_end..];
        if !unit.is_empty() && !["GB", "MB", "KB", "TB"].contains(&unit.to_uppercase().as_str()) {
            return Err(format!("Invalid unit in: {val}"));
        }
    } else {
        if !val.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("Invalid value: {val}"));
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn save_wsl_config(memory: String, processors: String, swap: String) -> Result<(), String> {
    // Validate inputs before writing to config file
    validate_wsl_value(&memory, true)?;
    validate_wsl_value(&processors, false)?;
    validate_wsl_value(&swap, true)?;

    let userprofile =
        std::env::var("USERPROFILE").map_err(|_| "USERPROFILE environment variable not set".to_string())?;
    let config_path = std::path::Path::new(&userprofile).join(".wslconfig");

    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let existing = if config_path.exists() {
            std::fs::read_to_string(&config_path).map_err(|e| format!("Failed to read .wslconfig: {e}"))?
        } else {
            String::new()
        };
        let content = wsl2_with_resources(&existing, &memory, &processors, &swap);
        std::fs::write(&config_path, content).map_err(|e| format!("Failed to write .wslconfig: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("spawn_blocking join failed: {e}"))??;

    Ok(())
}

/// `.wslconfig` with `memory`, `processors` and `swap` in `[wsl2]` set (an
/// empty one left out), and everything else in it as it was: the user's
/// other `[wsl2]` keys (`networkingMode`, `nestedVirtualization`, …) and
/// other sections.
fn wsl2_with_resources(existing: &str, memory: &str, processors: &str, swap: &str) -> String {
    let ours = ["memory", "processors", "swap"];
    let set: Vec<String> = [("memory", memory), ("processors", processors), ("swap", swap)]
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    let mut out: Vec<String> = Vec::new();
    let mut in_wsl2 = false;
    let mut found = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_wsl2 = trimmed.eq_ignore_ascii_case("[wsl2]");
            out.push(line.to_string());
            if in_wsl2 && !found {
                found = true;
                out.extend(set.iter().cloned());
            }
            continue;
        }
        let key = trimmed
            .split('=')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if in_wsl2 && ours.contains(&key.as_str()) {
            continue;
        }
        out.push(line.to_string());
    }
    if !found {
        let mut section = vec!["[wsl2]".to_string()];
        section.extend(set);
        if !out.is_empty() {
            section.push(String::new());
        }
        out.splice(0..0, section);
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

#[cfg(test)]
mod wslconfig_tests {
    use super::wsl2_with_resources;

    #[test]
    fn resources_are_set_and_the_rest_is_kept() {
        let existing = "[wsl2]\nnestedVirtualization=true\nMemory=64GB\nnetworkingMode=mirrored\n\n[experimental]\nautoMemoryReclaim=gradual\n";
        assert_eq!(
            wsl2_with_resources(existing, "16GB", "8", ""),
            "[wsl2]\nmemory=16GB\nprocessors=8\nnestedVirtualization=true\nnetworkingMode=mirrored\n\n[experimental]\nautoMemoryReclaim=gradual\n"
        );
        assert_eq!(wsl2_with_resources("", "4GB", "", ""), "[wsl2]\nmemory=4GB\n");
        assert_eq!(
            wsl2_with_resources("[experimental]\nx=1\n", "4GB", "", "0"),
            "[wsl2]\nmemory=4GB\nswap=0\n\n[experimental]\nx=1\n"
        );
    }
}

// --- General Settings ---

/// Read intercept_docker_desktop_urls directly from config file (no daemon needed).
/// Used by the deep link handler which may fire before the daemon is connected.
#[tauri::command]
pub async fn get_intercept_docker_urls() -> Result<bool, String> {
    let config = orca_core::config::OrcaConfig::load().map_err(|e| format!("{e}"))?;
    Ok(config.intercept_docker_desktop_urls)
}

#[tauri::command]
pub async fn get_general_settings() -> Result<serde_json::Value, String> {
    get_json("/settings/general").await
}

#[tauri::command]
pub async fn save_general_settings(
    app: tauri::AppHandle,
    start_on_login: bool,
    show_tray_icon: bool,
    show_in_dock: Option<bool>,
    telemetry: bool,
    intercept_docker_desktop_urls: bool,
) -> Result<(), String> {
    let show_in_dock = show_in_dock.unwrap_or(true);
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/settings/general"))
        .json(&serde_json::json!({
            "start_on_login": start_on_login,
            "show_tray_icon": show_tray_icon,
            "show_in_dock": show_in_dock,
            "telemetry": telemetry,
            "intercept_docker_desktop_urls": intercept_docker_desktop_urls,
        }))
        .send()
        .await
        .map_err(|e| format!("Failed to save general settings: {e}"))?;

    if resp.status().is_success() {
        crate::tray::apply_presence(&app, show_tray_icon, show_in_dock);
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

// --- Lima VM Settings ---

#[tauri::command]
pub async fn get_lima_settings() -> Result<serde_json::Value, String> {
    get_json("/settings/lima").await
}

#[tauri::command]
pub async fn save_lima_settings(
    name: String,
    cpus: u32,
    memory_gib: u32,
    disk_gib: u32,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let long_client = authed_client_with_timeout(600);
    long_client
        .post(format!("{base}/settings/lima"))
        .json(&serde_json::json!({ "name": name, "cpus": cpus, "memory_gib": memory_gib, "disk_gib": disk_gib }))
        .send()
        .await
        .map_err(|e| format!("Lima settings failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn save_ai_settings(
    provider: String,
    api_key: String,
    model: String,
    url: Option<String>,
) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/settings/ai"))
        .json(&serde_json::json!({
            "provider": provider,
            "api_key": api_key,
            "model": model,
            "url": url,
        }))
        .send()
        .await
        .map_err(|e| format!("Cannot reach daemon: {e}"))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn get_ai_settings() -> Result<serde_json::Value, String> {
    get_json("/settings/ai").await
}

#[tauri::command]
pub async fn list_ai_models() -> Result<serde_json::Value, String> {
    get_json("/settings/ai/models").await
}

/// Ollama, LM Studio and llama.cpp servers running on this machine.
#[tauri::command]
pub async fn ai_local_servers() -> Result<serde_json::Value, String> {
    get_json("/ai/local-servers").await
}

#[tauri::command]
pub async fn start_daemon(app: tauri::AppHandle) -> Result<String, String> {
    let dm = app.state::<Arc<daemon::DaemonManager>>();
    dm.start().await?;
    Ok("Daemon started".into())
}

/// The end of Orca's VM's console, read directly so it works while the
/// daemon is down. `{vm, text}`.
#[tauri::command]
pub async fn vm_console() -> serde_json::Value {
    let vm = orca_core::vm_boot::lima_vm();
    let text = vm.as_deref().and_then(|vm| orca_core::vm_boot::console_tail(vm, 200));
    serde_json::json!({ "vm": vm, "text": text })
}

/// Gather what's known about Orca's engine into a folder, for a person or an
/// AI tool. Works while the daemon is down.
#[tauri::command]
pub async fn vm_diagnosis(problem: String) -> Result<orca_core::vm_boot::Diagnosis, String> {
    let problem = problem.trim().chars().take(500).collect::<String>();
    tokio::task::spawn_blocking(move || orca_core::vm_boot::write_diagnosis(&problem, env!("CARGO_PKG_VERSION")))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("Couldn't write the diagnosis: {e}"))
}

/// System Health's "Save diagnostics…": the daemon's support bundle (a
/// zip), saved where the user picks. Without a daemon, the bundle of what
/// can be read here. The path, or `None` when cancelled.
#[tauri::command]
pub async fn save_diagnostics(app: tauri::AppHandle, title: Option<String>) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let name = orca_core::diagnostics::file_name();
    let picked = tokio::task::spawn_blocking(move || {
        let mut d = app.dialog().file().set_file_name(&name).add_filter("Zip", &["zip"]);
        if let Some(t) = title {
            d = d.set_title(t);
        }
        d.blocking_save_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(path) = picked.and_then(|p| p.into_path().ok()) else {
        return Ok(None);
    };
    let who = format!("Orca Desktop {}", env!("CARGO_PKG_VERSION"));
    let from_daemon = async {
        let resp = authed_client_with_timeout(180)
            .get(format!("{}/system/diagnostics", daemon_url()))
            .query(&[("client", who.as_str())])
            .send()
            .await
            .map_err(|e| format!("Daemon connection failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(daemon_error(resp).await);
        }
        resp.bytes().await.map(|b| b.to_vec()).map_err(|e| e.to_string())
    };
    let zip = match from_daemon.await {
        Ok(zip) => zip,
        Err(reason) => {
            tracing::warn!("Diagnostics from the daemon failed ({reason}); bundling what's here");
            tokio::task::spawn_blocking(move || orca_core::diagnostics::local_zip(&who, &reason))
                .await
                .map_err(|e| e.to_string())?
        }
    };
    std::fs::write(&path, zip).map_err(|e| format!("Couldn't write {}: {e}", path.display()))?;
    Ok(Some(path.to_string_lossy().to_string()))
}

/// Open a terminal running Claude Code or Codex in a diagnosis folder,
/// with the folder's prompt. macOS only for now (Terminal.app opens a
/// `.command` file in the user's login shell, so their PATH applies).
#[tauri::command]
pub async fn ask_ai_about_engine(tool: String, dir: String) -> Result<(), String> {
    let (cmd, name) = match tool.as_str() {
        "claude" => ("claude", "Claude Code"),
        "codex" => ("codex", "Codex"),
        _ => return Err(format!("unknown tool {tool}")),
    };
    // Only folders `vm_diagnosis` wrote.
    let base = orca_core::config::OrcaConfig::config_path()
        .parent()
        .map(|p| p.join("diagnosis"))
        .ok_or("no config folder")?;
    let dir = std::path::PathBuf::from(&dir)
        .canonicalize()
        .map_err(|e| format!("{dir}: {e}"))?;
    if !dir.starts_with(base.canonicalize().unwrap_or(base)) || !dir.join("prompt.txt").is_file() {
        return Err("Not a diagnosis folder".into());
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::PermissionsExt;
        let quoted = format!("'{}'", dir.display().to_string().replace('\'', "'\\''"));
        let script = format!(
            "#!/bin/zsh -l\ncd {quoted} || exit 1\nif ! command -v {cmd} >/dev/null 2>&1; then\n  echo '{name} ({cmd}) is not installed, or not on your PATH.'\n  echo 'The diagnosis is in this folder: start with README.md.'\n  exec $SHELL -l\nfi\nexec {cmd} \"$(cat prompt.txt)\"\n"
        );
        let file = dir.join(format!("ask-{cmd}.command"));
        std::fs::write(&file, script).map_err(|e| e.to_string())?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        std::process::Command::new("open")
            .args(["-a", "Terminal"])
            .arg(&file)
            .spawn()
            .map_err(|e| format!("Could not open Terminal: {e}"))?;
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = name;
        Err(format!(
            "Open a terminal in {} and run {cmd} with the prompt in prompt.txt",
            dir.display()
        ))
    }
}

/// Quit the program holding the daemon's port, after the user said so on
/// the connection screen. Only while it still holds the port: a PID can be
/// reused by something else in the meantime.
#[tauri::command]
pub async fn quit_port_holder(pid: u32) -> Result<String, String> {
    match daemon::port_holder(daemon::PORT) {
        Some(h) if h.pid == pid => {
            daemon::quit_process(pid).await;
            match daemon::port_holder(daemon::PORT) {
                Some(h) if h.pid == pid => Err(format!("{} (PID {pid}) didn't quit", h.name)),
                _ => Ok(format!("Quit {}", h.name)),
            }
        }
        _ => Ok("That program no longer holds the port".into()),
    }
}

/// The local daemon's version when it differs from this app's, and what
/// holds its port; `null` when they match, or when a remote host is in use.
#[tauri::command]
pub async fn daemon_version_mismatch() -> Option<daemon::VersionMismatch> {
    if DAEMON_URL_OVERRIDE.read().map(|g| g.is_some()).unwrap_or(false) {
        return None;
    }
    daemon::version_mismatch().await
}

#[tauri::command]
pub async fn stop_daemon(app: tauri::AppHandle) -> Result<String, String> {
    let dm = app.state::<Arc<daemon::DaemonManager>>();
    dm.stop_and_wait().await;
    Ok("Daemon stopped".into())
}

#[tauri::command]
pub async fn get_daemon_info() -> Result<serde_json::Value, String> {
    let log_path = orca_core::config::OrcaConfig::config_path()
        .parent()
        .map(|p| p.join("daemon.log"))
        .unwrap_or_default();

    // Read only the last 64 KiB of the log. A long-running daemon can
    // grow `daemon.log` to many MB; slurping the whole file into memory
    // on every settings-panel refresh is wasteful and blocks the tokio
    // worker. Seek to `len - 64KiB` and parse from there.
    const TAIL_BYTES: u64 = 64 * 1024;
    let log_path_clone = log_path.clone();
    let log_tail = tokio::task::spawn_blocking(move || -> String {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = match std::fs::File::open(&log_path_clone) {
            Ok(f) => f,
            Err(_) => return String::new(),
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(TAIL_BYTES);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return String::new();
        }
        let mut buf = Vec::with_capacity(TAIL_BYTES as usize);
        if file.read_to_end(&mut buf).is_err() {
            return String::new();
        }
        let text = String::from_utf8_lossy(&buf);
        // If we seeked into the middle of a line, drop the partial
        // leading line so the user doesn't see a mangled entry.
        let trimmed: &str = if start > 0 {
            match text.find('\n') {
                Some(pos) => &text[pos + 1..],
                None => &text,
            }
        } else {
            &text
        };
        // Keep at most the last 100 lines — matches previous behaviour.
        trimmed
            .lines()
            .rev()
            .take(100)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    })
    .await
    .unwrap_or_default();

    Ok(serde_json::json!({
        "binary_path": daemon::find_daemon_binary(),
        "port": 9477,
        "config_path": orca_core::config::OrcaConfig::config_path().to_string_lossy(),
        "log_path": log_path.to_string_lossy(),
        "log_tail": log_tail,
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

#[tauri::command]
pub async fn check_for_updates(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
    use tauri_plugin_updater::UpdaterExt;
    let updater = app.updater().map_err(|e| format!("Updater not available: {e}"))?;

    match updater.check().await {
        Ok(Some(update)) => Ok(serde_json::json!({
            "available": true,
            "version": update.version,
            "body": update.body,
        })),
        Ok(None) => Ok(serde_json::json!({
            "available": false,
        })),
        Err(e) => Err(format!("Update check failed: {e}")),
    }
}

#[tauri::command]
pub async fn get_api_token() -> Result<String, String> {
    load_api_token().ok_or_else(|| "No API token configured".to_string())
}

#[tauri::command]
pub async fn get_ca_certificate() -> Result<String, String> {
    let base = daemon_url();
    let resp = reqwest::Client::new()
        .get(format!("{base}/ca/certificate"))
        .send()
        .await
        .map_err(|e| format!("Failed to fetch CA certificate: {e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.text()
        .await
        .map_err(|e| format!("Failed to read CA certificate: {e}"))
}

#[tauri::command]
pub async fn get_ca_info() -> Result<serde_json::Value, String> {
    get_json("/ca/info").await
}

/// Bound on content that any frontend can write via `write_temp_file`.
const MAX_TEMP_FILE_BYTES: usize = 16 * 1024 * 1024;

/// Allowlist of extensions that may be written via `write_temp_file`.
/// Matched against the lowercased suffix of the sanitized filename.
/// These are inert data formats — none of them trigger script execution
/// when opened by the OS default handler on Linux / macOS / Windows.
/// `.html` is deliberately NOT in this list: opening HTML via the browser
/// would execute inline JS, and opening it as a file could also run JS.
/// `.pem` is inert (no OS handler executes it) and is required by the
/// "Download CA certificate" flow in SettingsPage.
const ALLOWED_TEMP_EXTENSIONS: &[&str] = &[
    ".yml", ".yaml", ".json", ".log", ".txt", ".tar", ".tar.gz", ".tgz", ".pem",
];

fn has_allowed_temp_extension(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ALLOWED_TEMP_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

#[tauri::command]
pub async fn write_temp_file(name: String, content: String) -> Result<String, String> {
    if content.len() > MAX_TEMP_FILE_BYTES {
        return Err(format!(
            "File too large ({} > {MAX_TEMP_FILE_BYTES} bytes)",
            content.len()
        ));
    }
    let orca_tmp = orca_temp_dir();
    std::fs::create_dir_all(&orca_tmp).map_err(|e| format!("Failed to create temp dir: {e}"))?;
    // Sanitize: use only the filename component, reject path traversal.
    let safe_name = std::path::Path::new(&name)
        .file_name()
        .ok_or("Invalid filename")?
        .to_str()
        .ok_or("Invalid filename encoding")?;
    if safe_name.starts_with('.') || safe_name.is_empty() || safe_name.len() > 255 {
        return Err("Invalid filename".into());
    }
    // Extension allowlist: reject anything that could be executed by an OS
    // handler (e.g. .desktop, .bat, .command, .lnk, .html, .svg, .exe).
    if !has_allowed_temp_extension(safe_name) {
        return Err(format!(
            "Disallowed file extension for {safe_name}. Allowed: {}",
            ALLOWED_TEMP_EXTENSIONS.join(", ")
        ));
    }
    let path = orca_tmp.join(safe_name);
    // Open with create_new so we never follow a symlink or clobber a file
    // already in the temp dir.
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = match opts.open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Overwrite existing file we own: remove first, then create_new.
            let _ = std::fs::remove_file(&path);
            opts.open(&path).map_err(|e| format!("Failed to open temp file: {e}"))?
        }
        Err(e) => return Err(format!("Failed to open temp file: {e}")),
    };
    use std::io::Write;
    f.write_all(content.as_bytes())
        .map_err(|e| format!("Failed to write temp file: {e}"))?;
    Ok(path.to_string_lossy().to_string())
}

/// A per-app namespaced subdirectory of the system temp dir. Isolates our
/// files from anything else so `write_temp_file` can never clobber
/// unrelated files (e.g., files a user or another application placed in
/// `/tmp`).
fn orca_temp_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("orca-desktop")
}

/// Extensions that must never be dispatched via the OS default handler —
/// any of these could trigger arbitrary code execution or inline-JS through
/// the browser. Matched case-insensitively against the full suffix.
const DISALLOWED_OPEN_EXTENSIONS: &[&str] = &[
    ".desktop", ".sh", ".command", ".app", ".bat", ".cmd", ".ps1", ".exe", ".msi", ".lnk", ".html", ".htm", ".svg",
    ".xhtml", ".vbs", ".wsf",
];

#[tauri::command]
pub async fn open_file_in_browser(path: String) -> Result<(), String> {
    // Strict URL validation: we cannot trust a prefix check — `HtTp://`,
    // leading whitespace, or embedded credentials could otherwise slip past
    // and be handed to `open::that`, which on some platforms interprets
    // them as shell-escaped invocations.
    if let Ok(url) = url::Url::parse(&path) {
        let scheme = url.scheme();
        if scheme == "http" || scheme == "https" {
            if url.host_str().is_none_or(str::is_empty) {
                return Err("URL is missing a host".to_string());
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err("URLs containing credentials are not allowed".to_string());
            }
            if path.chars().any(char::is_whitespace) {
                return Err("URL must not contain whitespace".to_string());
            }
            return open::that(url.as_str()).map_err(|e| format!("Failed to open URL: {e}"));
        }
        // Any other scheme parsed as a URL (file:, javascript:, custom
        // protocols, …) is rejected outright. We intentionally do not fall
        // through to the local-file branch: treating a `file://` URL as a
        // filesystem path would bypass the canonicalization check.
        if scheme.len() > 1 {
            return Err(format!("Unsupported URL scheme: {scheme}"));
        }
        // A single-letter "scheme" is almost certainly a Windows drive
        // letter (e.g. `C:\foo`), so fall through to the local-file branch.
    }

    // For file paths, restrict to OUR per-app temp subdirectory — the
    // previous check of just the system temp dir was too permissive because
    // any other process can drop files there.
    let canonical = std::fs::canonicalize(&path).map_err(|e| format!("Invalid path: {e}"))?;
    let orca_tmp = match std::fs::canonicalize(orca_temp_dir()) {
        Ok(p) => p,
        Err(_) => return Err("Orca temp dir not initialised".to_string()),
    };
    if !canonical.starts_with(&orca_tmp) {
        return Err(format!(
            "Access denied: only Orca temp files can be opened (got: {}, expected under: {})",
            canonical.display(),
            orca_tmp.display()
        ));
    }
    // Belt-and-braces: even inside the temp dir, refuse to launch any
    // extension that could be executed by the OS handler. The writer-side
    // allowlist already blocks these, but this guards against files placed
    // by a different mechanism or a future change to `write_temp_file`.
    let name_lower = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if DISALLOWED_OPEN_EXTENSIONS.iter().any(|ext| name_lower.ends_with(ext)) {
        return Err(format!(
            "Refusing to launch executable/script file: {}",
            canonical.display()
        ));
    }
    open::that(&path).map_err(|e| format!("Failed to open file: {e}"))
}

#[tauri::command]
pub async fn reconnect_runtime() -> Result<serde_json::Value, String> {
    let base = daemon_url();
    client()
        .post(format!("{base}/settings/reconnect"))
        .send()
        .await
        .map_err(|e| format!("Reconnect failed: {e}"))?
        .daemon_json()
        .await
}

#[tauri::command]
pub async fn cleanup(scope: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    const ALLOWED_SCOPES: &[&str] = &[
        "containers",
        "images",
        "volumes",
        "networks",
        "build_cache",
        "templates",
        "vms",
        "config",
        "all",
    ];
    if !ALLOWED_SCOPES.contains(&scope.as_str()) {
        return Err(format!("Invalid cleanup scope: {scope}"));
    }
    client()
        .post(format!("{base}/settings/cleanup"))
        .json(&serde_json::json!({ "scope": scope }))
        .send()
        .await
        .map_err(|e| format!("Cleanup failed: {e}"))?
        .daemon_json()
        .await
}

/// The only directory the frontend is allowed to read from / write to via
/// `read_file` / `save_compose_file`. Without this confinement, any
/// JS-reachable call could read or write arbitrary YAML-extensioned files
/// anywhere on disk — a symlink or well-crafted path could then target
/// cron files, SSH configs, etc.
fn stacks_base_dir() -> std::path::PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("orca")
        .join("stacks")
}

/// Expose the resolved absolute stacks directory path to the frontend.
/// Previously the Compose Wizard hard-coded `~/.config/orca/stacks` and
/// that tilde was never expanded — every Save Only call was rejected by
/// `validate_compose_path` with "Path must be absolute".
#[tauri::command]
pub async fn get_stacks_dir() -> Result<String, String> {
    let p = stacks_base_dir();
    // Ensure the directory exists so callers can canonicalize immediately.
    std::fs::create_dir_all(&p).map_err(|e| format!("Failed to create stacks dir: {e}"))?;
    Ok(p.to_string_lossy().to_string())
}

fn validate_compose_path(path: &str) -> Result<std::path::PathBuf, String> {
    let p = std::path::Path::new(path);
    let fname = p.file_name().and_then(|f| f.to_str()).unwrap_or("");
    if !(fname.ends_with(".yml") || fname.ends_with(".yaml")) {
        return Err("Only .yml/.yaml files can be read or written".to_string());
    }
    if path.contains("..") {
        return Err("Path must not contain '..'".to_string());
    }
    // Require an absolute path; relative paths depend on CWD and are easy
    // to abuse.
    if !p.is_absolute() {
        return Err("Path must be absolute".into());
    }

    // Canonicalize the base FIRST without modifying the filesystem.
    let base = stacks_base_dir();
    let base_canonical = match std::fs::canonicalize(&base) {
        Ok(c) => c,
        Err(_) => {
            std::fs::create_dir_all(&base).map_err(|e| format!("Failed to create stacks dir: {e}"))?;
            std::fs::canonicalize(&base).map_err(|e| format!("Failed to canonicalize stacks dir: {e}"))?
        }
    };

    // Containment check BEFORE any mkdir on the user-supplied path. We
    // canonicalize the nearest existing ancestor (not the user path's
    // parent), then join the remaining unresolved tail, and check the
    // lexical prefix. Only once that passes do we ensure the parent
    // directory exists for save operations.
    let mut existing = p.to_path_buf();
    let mut tail = std::path::PathBuf::new();
    loop {
        if existing.exists() {
            break;
        }
        match existing.file_name() {
            Some(f) => {
                let mut new_tail = std::path::PathBuf::from(f);
                new_tail.push(&tail);
                tail = new_tail;
            }
            None => return Err("Invalid path".into()),
        }
        if !existing.pop() {
            return Err("Invalid path".into());
        }
    }
    let existing_canonical = std::fs::canonicalize(&existing).map_err(|e| format!("Invalid path: {e}"))?;
    let pb = existing_canonical.join(&tail);
    if !pb.starts_with(&base_canonical) {
        return Err(format!(
            "Access denied: path must be inside {}",
            base_canonical.display()
        ));
    }

    // Safe to create missing parent dirs now.
    if let Some(parent) = pb.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Failed to ensure parent dir: {e}"))?;
    }
    Ok(pb)
}

/// Open a file without following symlinks (Unix). On non-Unix, fall back
/// to a regular open — which follows symlinks, but the only current
/// non-Unix Orca target is Windows + WSL, where the stacks dir is under
/// `$APPDATA` and symlink attacks are less practical.
fn open_no_follow_read(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new().read(true).open(path)
    }
}

fn open_no_follow_write(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
    }
}

#[tauri::command]
pub async fn read_file(path: String) -> Result<String, String> {
    let pb = validate_compose_path(&path)?;
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut f = open_no_follow_read(&pb).map_err(|e| format!("Failed to open file: {e}"))?;
        let mut buf = String::new();
        f.read_to_string(&mut buf)
            .map_err(|e| format!("Failed to read file: {e}"))?;
        Ok::<_, String>(buf)
    })
    .await
    .map_err(|e| format!("read_file task panicked: {e}"))?
}

#[tauri::command]
pub async fn save_compose_file(path: String, content: String, create_new: Option<bool>) -> Result<(), String> {
    let pb = validate_compose_path(&path)?;
    let create_new = create_new.unwrap_or(false);
    let stack = pb
        .parent()
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    // Basic validation: content must not be empty and must be bounded.
    if content.trim().is_empty() {
        return Err("Content cannot be empty".to_string());
    }
    if content.len() > 10 * 1024 * 1024 {
        return Err("Compose file too large (max 10 MiB)".to_string());
    }
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let opened = if create_new {
            // Only for a new stack: refuse in one step if the file exists.
            std::fs::OpenOptions::new().write(true).create_new(true).open(&pb)
        } else {
            open_no_follow_write(&pb)
        };
        let mut f = opened.map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => {
                format!("A stack named '{stack}' already exists. Choose another name.")
            }
            _ => format!("Failed to open file: {e}"),
        })?;
        f.write_all(content.as_bytes())
            .map_err(|e| format!("Failed to save compose file: {e}"))?;
        Ok::<_, String>(())
    })
    .await
    .map_err(|e| format!("save_compose_file task panicked: {e}"))?
}

#[tauri::command]
pub async fn check_ports(ports: Vec<u16>) -> Result<serde_json::Value, String> {
    // Skip port check for remote hosts — we can't check remote ports from here
    if DAEMON_URL_OVERRIDE.read().map(|g| g.is_some()).unwrap_or(false) {
        return Ok(serde_json::json!({ "conflicts": [] }));
    }
    let mut conflicts = Vec::new();
    for port in &ports {
        // Try to bind — if it fails, the port is in use
        match std::net::TcpListener::bind(("127.0.0.1", *port)) {
            Ok(_) => {} // Port is available (listener drops immediately)
            Err(_) => conflicts.push(*port),
        }
    }
    // Windows: a port another WSL distro holds is taken for Orca's engine
    // too, and binding here doesn't see it; the daemon checks from WSL.
    let mut in_wsl = Vec::new();
    if cfg!(windows)
        && let Ok(held) = get_json::<serde_json::Value>("/ports/held-in-wsl").await
        && let Some(held) = held["ports"].as_array()
    {
        let held: Vec<u64> = held.iter().filter_map(|p| p.as_u64()).collect();
        in_wsl = ports
            .iter()
            .copied()
            .filter(|p| held.contains(&u64::from(*p)) && !conflicts.contains(p))
            .collect();
    }
    Ok(serde_json::json!({ "conflicts": conflicts, "in_wsl": in_wsl }))
}

// --- Remote Host Management ---

#[tauri::command]
pub async fn list_remote_hosts() -> Result<Vec<serde_json::Value>, String> {
    let config = orca_core::config::OrcaConfig::load().map_err(|e| format!("{e}"))?;
    Ok(config
        .remote_hosts
        .iter()
        .map(|h| {
            serde_json::json!({
                "id": h.id,
                "name": h.name,
                "url": h.url,
                "tls_verify": h.tls_verify,
                "tags": h.tags,
            })
        })
        .collect())
}

#[tauri::command]
pub async fn add_remote_host(
    name: String,
    url: String,
    token: String,
    tls_verify: bool,
    tags: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    // Generate a unique ID from timestamp + simple hash
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let id = format!("{:x}{:04x}", now.as_millis(), now.subsec_nanos() & 0xFFFF);
    // Normalize URL: store just scheme://host:port (daemon_url() appends /api/v1)
    let url = normalize_daemon_url(&url);
    crate::config_write::apply(orca_core::config::ConfigPatch {
        upsert_remote_hosts: vec![orca_core::config::RemoteHostChange {
            id: id.clone(),
            name,
            url,
            token: Some(token),
            tls_verify,
            tags: Some(tags.unwrap_or_default()),
        }],
        ..Default::default()
    })
    .await?;
    Ok(serde_json::json!({ "id": id }))
}

#[tauri::command]
pub async fn update_remote_host(
    id: String,
    name: String,
    url: String,
    token: String,
    tls_verify: bool,
    tags: Option<Vec<String>>,
) -> Result<(), String> {
    let config = orca_core::config::OrcaConfig::load().map_err(|e| format!("{e}"))?;
    let host = config
        .remote_hosts
        .iter()
        .find(|h| h.id == id)
        .ok_or("Host not found")?;
    let original_url = host.url.clone();
    // Normalize URL: store just scheme://host:port (daemon_url() appends /api/v1)
    let new_url = normalize_daemon_url(&url);
    // If token is "__KEEP__", preserve the existing token
    let keep_token = token == "__KEEP__";
    let new_token = if keep_token { host.token.clone() } else { token };
    let new_tls = tls_verify;
    crate::config_write::apply(orca_core::config::ConfigPatch {
        upsert_remote_hosts: vec![orca_core::config::RemoteHostChange {
            id,
            name,
            url: new_url.clone(),
            token: (!keep_token).then(|| new_token.clone()),
            tls_verify,
            tags,
        }],
        ..Default::default()
    })
    .await?;

    // Only refresh the active-host override if THIS host is the one currently
    // active — compare by the pre-edit URL so changes to name/tags of an
    // inactive host don't silently switch the active target.
    if let Ok(guard) = DAEMON_URL_OVERRIDE.read() {
        let is_active = guard.as_ref().map(|(u, _, _)| u == &original_url).unwrap_or(false);
        drop(guard);
        if is_active && let Ok(mut w) = DAEMON_URL_OVERRIDE.write() {
            *w = Some((new_url, new_token, new_tls));
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn remove_remote_host(id: String) -> Result<(), String> {
    let config = orca_core::config::OrcaConfig::load().map_err(|e| format!("{e}"))?;
    // Find the URL of the host being removed before we drop it
    let removed_url = config.remote_hosts.iter().find(|h| h.id == id).map(|h| h.url.clone());
    crate::config_write::apply(orca_core::config::ConfigPatch {
        remove_remote_hosts: vec![id],
        ..Default::default()
    })
    .await?;
    // Only switch back to local if the removed host was the active one
    if let Some(removed_url) = removed_url
        && let Ok(mut guard) = DAEMON_URL_OVERRIDE.write()
        && let Some((active_url, _, _)) = guard.as_ref()
        && *active_url == removed_url
    {
        *guard = None;
    }
    Ok(())
}

#[tauri::command]
pub async fn switch_host(id: Option<String>) -> Result<serde_json::Value, String> {
    if let Some(id) = id {
        let config = orca_core::config::OrcaConfig::load().map_err(|e| format!("{e}"))?;
        let host = config
            .remote_hosts
            .iter()
            .find(|h| h.id == id)
            .ok_or("Host not found")?;
        let mut guard = DAEMON_URL_OVERRIDE.write().map_err(|e| format!("{e}"))?;
        *guard = Some((host.url.clone(), host.token.clone(), host.tls_verify));
        Ok(serde_json::json!({ "host": host.name, "url": host.url }))
    } else {
        let mut guard = DAEMON_URL_OVERRIDE.write().map_err(|e| format!("{e}"))?;
        *guard = None;
        Ok(serde_json::json!({ "host": "Local", "url": LOCAL_DAEMON_BASE }))
    }
}

#[tauri::command]
pub async fn get_active_host() -> Result<serde_json::Value, String> {
    if let Ok(guard) = DAEMON_URL_OVERRIDE.read()
        && let Some((url, _, _)) = guard.as_ref()
    {
        // Find the matching host name from config
        if let Ok(config) = orca_core::config::OrcaConfig::load()
            && let Some(host) = config.remote_hosts.iter().find(|h| &h.url == url)
        {
            return Ok(serde_json::json!({
                "id": host.id,
                "name": host.name,
                "url": host.url,
                "is_remote": true,
            }));
        }
        return Ok(serde_json::json!({
            "id": null,
            "name": "Remote",
            "url": url,
            "is_remote": true,
        }));
    }
    Ok(serde_json::json!({
        "id": null,
        "name": "Local",
        "url": LOCAL_DAEMON_BASE,
        "is_remote": false,
    }))
}

#[tauri::command]
pub async fn test_remote_host(url: String, token: String, tls_verify: bool) -> Result<serde_json::Value, String> {
    // Normalize to scheme://host:port then append /api/v1
    let base = format!("{}/api/v1", normalize_daemon_url(&url));

    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(5));
    if !tls_verify {
        builder = builder.danger_accept_invalid_certs(true);
    }
    let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());
    // Test connectivity (health endpoint — no auth required)
    let health_resp = client
        .get(format!("{base}/health"))
        .send()
        .await
        .map_err(|e| format!("Connection failed: {e}"))?;
    let health: serde_json::Value = health_resp.daemon_json().await?;

    // Test authentication (containers endpoint — requires valid token)
    let auth_resp = client
        .get(format!("{base}/containers"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| format!("Auth test failed: {e}"))?;

    let auth_ok = auth_resp.status().is_success();
    let version = health.get("version").and_then(|v| v.as_str()).unwrap_or("unknown");

    if !auth_ok {
        return Err(format!(
            "Connected to daemon v{version}, but authentication failed. Check your API token."
        ));
    }

    Ok(serde_json::json!({
        "status": "ok",
        "version": version,
        "authenticated": true,
    }))
}

/// Probe a host (local or remote) to gather health, container, and image data.
/// For remote hosts, pass the host ID. For local, pass None.
#[tauri::command]
pub async fn probe_host(host_id: Option<String>) -> Result<serde_json::Value, String> {
    let (url, token, tls_verify) = if let Some(ref id) = host_id {
        let config = orca_core::config::OrcaConfig::load().map_err(|e| format!("{e}"))?;
        let host = config
            .remote_hosts
            .iter()
            .find(|h| h.id == *id)
            .ok_or("Host not found")?;
        (host.url.clone(), host.token.clone(), host.tls_verify)
    } else {
        // Local host
        let token = load_api_token().unwrap_or_default();
        (LOCAL_DAEMON_BASE.to_string(), token, true)
    };

    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(5));
    if !tls_verify {
        builder = builder.danger_accept_invalid_certs(true);
    }
    let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());

    // Health check
    let api_url = format!("{}/api/v1", normalize_daemon_url(&url));
    let resp = client
        .get(format!("{api_url}/health"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    // Non-2xx (e.g. 5xx from a daemon that is up but unhealthy, or 401 from
    // a bad token) must NOT count as online — the caller uses `online=true`
    // to decide whether to surface the host in fleet dashboards.
    if !resp.status().is_success() {
        return Ok(serde_json::json!({
            "online": false,
            "error": format!("http {}", resp.status()),
        }));
    }
    let health = resp.json::<serde_json::Value>().await.map_err(|e| format!("{e}"))?;
    // A daemon that is up but missing `version` in its health response is
    // almost certainly NOT a real Orca daemon (or is a broken/partial one).
    // Treat it as offline rather than report misleading `version=null`.
    let version = match health.get("version").and_then(|v| v.as_str()) {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => {
            return Ok(serde_json::json!({
                "online": false,
                "error": "health response missing version",
            }));
        }
    };

    // System health (resources)
    let system = match client
        .get(format!("{api_url}/system/health"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
    {
        Ok(resp) => resp.json::<serde_json::Value>().await.ok(),
        Err(_) => None,
    };

    // Container list
    let containers = match client
        .get(format!("{api_url}/containers"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
    {
        Ok(resp) => resp.json::<Vec<serde_json::Value>>().await.ok(),
        Err(_) => None,
    };

    let running = containers.as_ref().map(|c| {
        c.iter()
            .filter(|c| c.get("state").and_then(|s| s.as_str()) == Some("Running"))
            .count()
    });
    let total = containers.as_ref().map(|c| c.len());

    // Images count
    let images_total = match client
        .get(format!("{api_url}/images"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
    {
        Ok(resp) => resp.json::<Vec<serde_json::Value>>().await.ok().map(|v| v.len()),
        Err(_) => None,
    };

    Ok(serde_json::json!({
        "online": true,
        "version": version,
        "docker_connected": system.as_ref().and_then(|s| s.get("docker_connected").and_then(|v| v.as_bool())),
        "cpu_count": system.as_ref().and_then(|s| s["system_resources"]["cpu_count"].as_u64()),
        "memory_total": system.as_ref().and_then(|s| s["system_resources"]["memory_total_bytes"].as_u64()),
        "memory_available": system.as_ref().and_then(|s| s["system_resources"]["memory_available_bytes"].as_u64()),
        "disk_usage_percent": system.as_ref().and_then(|s| s["system_resources"]["disk_usage_percent"].as_f64()),
        "containers_running": running,
        "containers_total": total,
        "images_total": images_total,
        "os": system.as_ref().and_then(|s| s.get("os").and_then(|v| v.as_str())),
        "arch": system.as_ref().and_then(|s| s.get("arch").and_then(|v| v.as_str())),
    }))
}

/// Probe all configured hosts (local + remote) for health status.
/// Returns a lightweight list of { id, name, online, version } for fleet monitoring.
#[tauri::command]
pub async fn probe_all_hosts() -> Result<Vec<serde_json::Value>, String> {
    let config = orca_core::config::OrcaConfig::load().map_err(|e| format!("{e}"))?;

    // Two clients: one that verifies TLS, one that doesn't. Kept for the
    // app's lifetime: this runs every minute.
    static PROBE_CLIENTS: OnceLock<(reqwest::Client, reqwest::Client)> = OnceLock::new();
    let (verify_client, noverify_client) = PROBE_CLIENTS.get_or_init(|| {
        let build = |verify: bool| {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .connect_timeout(std::time::Duration::from_secs(3))
                .danger_accept_invalid_certs(!verify)
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        };
        (build(true), build(false))
    });

    let mut results = Vec::new();

    // Check local daemon (always verify — it's localhost)
    let local_token = load_api_token().unwrap_or_default();
    let local_result = verify_client
        .get(format!("{LOCAL_DAEMON_BASE}/api/v1/health"))
        .header("Authorization", format!("Bearer {local_token}"))
        .send()
        .await;
    let (local_online, local_version) = match local_result {
        Ok(resp) => {
            if let Ok(json) = resp.json::<serde_json::Value>().await {
                (true, json.get("version").and_then(|v| v.as_str()).map(String::from))
            } else {
                (true, None)
            }
        }
        Err(_) => (false, None),
    };
    results.push(serde_json::json!({
        "id": serde_json::Value::Null,
        "name": "Local",
        "online": local_online,
        "version": local_version,
    }));

    // Check each remote host, respecting tls_verify per host
    for host in &config.remote_hosts {
        let client = if host.tls_verify {
            &verify_client
        } else {
            &noverify_client
        };
        let api_url = format!("{}/api/v1", normalize_daemon_url(&host.url));
        let resp = client
            .get(format!("{api_url}/health"))
            .header("Authorization", format!("Bearer {}", host.token))
            .send()
            .await;
        let (online, version) = match resp {
            Ok(r) => {
                if r.status().is_success() {
                    if let Ok(json) = r.json::<serde_json::Value>().await {
                        (true, json.get("version").and_then(|v| v.as_str()).map(String::from))
                    } else {
                        (true, None)
                    }
                } else {
                    (false, None)
                }
            }
            Err(_) => (false, None),
        };
        results.push(serde_json::json!({
            "id": host.id,
            "name": host.name,
            "online": online,
            "version": version,
        }));
    }

    Ok(results)
}

// --- Host Comparison ---

/// Compare two or more hosts side-by-side: fetch containers, images, and system health for each.
/// host_ids contains host IDs (or null for local).
#[tauri::command]
pub async fn compare_hosts(host_ids: Vec<Option<String>>) -> Result<serde_json::Value, String> {
    let config = orca_core::config::OrcaConfig::load().map_err(|e| format!("{e}"))?;
    let local_token = load_api_token().unwrap_or_default();

    let mut host_results = Vec::new();

    for host_id in &host_ids {
        let (url, token, tls_verify, name) = if let Some(id) = host_id {
            let host = config
                .remote_hosts
                .iter()
                .find(|h| h.id == *id)
                .ok_or_else(|| format!("Host not found: {id}"))?;
            (host.url.clone(), host.token.clone(), host.tls_verify, host.name.clone())
        } else {
            (
                LOCAL_DAEMON_BASE.to_string(),
                local_token.clone(),
                true,
                "Local".to_string(),
            )
        };

        let mut builder = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .connect_timeout(std::time::Duration::from_secs(5));
        if !tls_verify {
            builder = builder.danger_accept_invalid_certs(true);
        }
        let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());
        let api_url = format!("{}/api/v1", normalize_daemon_url(&url));

        // Fetch containers
        let containers = match client
            .get(format!("{api_url}/containers"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
        {
            Ok(resp) => resp
                .json::<serde_json::Value>()
                .await
                .ok()
                .unwrap_or(serde_json::json!([])),
            Err(_) => serde_json::json!([]),
        };

        // Fetch images
        let images = match client
            .get(format!("{api_url}/images"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
        {
            Ok(resp) => resp
                .json::<serde_json::Value>()
                .await
                .ok()
                .unwrap_or(serde_json::json!([])),
            Err(_) => serde_json::json!([]),
        };

        // Fetch system health
        let health = match client
            .get(format!("{api_url}/system/health"))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await
        {
            Ok(resp) => resp
                .json::<serde_json::Value>()
                .await
                .ok()
                .unwrap_or(serde_json::json!({})),
            Err(_) => serde_json::json!({}),
        };

        host_results.push(serde_json::json!({
            "id": host_id,
            "name": name,
            "containers": containers,
            "images": images,
            "health": health,
        }));
    }

    Ok(serde_json::json!({ "hosts": host_results }))
}

// --- Auto-Deploy Rules ---

#[tauri::command]
pub async fn list_deploy_rules() -> Result<serde_json::Value, String> {
    get_json("/deploy/rules").await
}

#[tauri::command]
pub async fn save_deploy_rule(
    id: Option<String>,
    name: String,
    image_pattern: String,
    tag_filter: Option<String>,
    container_names: Option<Vec<String>>,
    webhook_secret: Option<String>,
    enabled: Option<bool>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let body = serde_json::json!({
        "id": id,
        "name": name,
        "image_pattern": image_pattern,
        "tag_filter": tag_filter.unwrap_or_default(),
        "container_names": container_names.unwrap_or_default(),
        "webhook_secret": webhook_secret,
        "enabled": enabled.unwrap_or(true),
    });
    let resp = client()
        .post(format!("{base}/deploy/rules"))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.json().await.map_err(|e| format!("{e}"))
}

#[tauri::command]
pub async fn delete_deploy_rule(id: String) -> Result<(), String> {
    delete(&format!("/deploy/rules/{}", urlencoding::encode(&id))).await
}

#[tauri::command]
pub async fn list_deploy_history() -> Result<serde_json::Value, String> {
    get_json("/deploy/history").await
}

#[tauri::command]
pub async fn test_deploy_webhook(image: String, tag: String) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/deploy/test"))
        .json(&serde_json::json!({ "image": image, "tag": tag }))
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.json().await.map_err(|e| format!("{e}"))
}

#[tauri::command]
pub async fn save_webhook_secret(secret: Option<String>) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/deploy/webhook-secret"))
        .json(&serde_json::json!({ "secret": secret }))
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    Ok(())
}

#[tauri::command]
pub async fn get_webhook_url() -> Result<String, String> {
    let base = daemon_url();
    Ok(format!("{base}/webhooks/github"))
}

/// Returns the base URL and auth token for the active daemon.
/// Used by frontend for direct fetch() calls (SSE streaming, etc.)
#[tauri::command]
pub async fn get_daemon_base() -> Result<serde_json::Value, String> {
    Ok(serde_json::json!({
        "url": daemon_url(),
        "token": active_api_token().unwrap_or_default(),
    }))
}

/// Returns a WebSocket URL for the active daemon with the auth token as query param.
/// Converts http(s) to ws(s) and appends the given path + token.
#[tauri::command]
pub async fn get_daemon_ws_url(path: String) -> Result<String, String> {
    // Reject paths containing '?' or '#' — those could let a malicious caller
    // override the appended `?token=...` query string or inject a fragment.
    if path.contains('?') || path.contains('#') {
        return Err("Invalid path: must not contain '?' or '#'".to_string());
    }
    let base = daemon_url();
    let ws_base = base.replace("https://", "wss://").replace("http://", "ws://");
    let token = active_api_token().unwrap_or_default();
    Ok(format!("{ws_base}{path}?token={}", urlencoding::encode(&token)))
}

// --- Scheduled Actions ---

#[tauri::command]
pub async fn list_schedules() -> Result<serde_json::Value, String> {
    get_json("/schedules").await
}

#[tauri::command]
pub async fn save_schedule(
    id: Option<String>,
    name: String,
    container: String,
    action: String,
    cron: String,
    enabled: Option<bool>,
    build_target: Option<String>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let body = serde_json::json!({
        "id": id,
        "name": name,
        "container": container,
        "action": action,
        "cron": cron,
        "enabled": enabled.unwrap_or(true),
        "build_target": build_target,
    });
    let resp = client()
        .post(format!("{base}/schedules"))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("{e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.json().await.map_err(|e| format!("{e}"))
}

#[tauri::command]
pub async fn delete_schedule(id: String) -> Result<(), String> {
    delete(&format!("/schedules/{}", urlencoding::encode(&id))).await
}

// --- Docker Hub Tag Autocomplete ---

#[tauri::command]
pub async fn fetch_image_tags(image: String) -> Result<Vec<String>, String> {
    let image = image.trim().to_string();
    if image.is_empty() {
        return Ok(vec![]);
    }

    // Determine namespace/repo for Docker Hub API
    let (namespace, repo) = if image.contains('/') {
        let parts: Vec<&str> = image.splitn(2, '/').collect();
        (parts[0].to_string(), parts[1].to_string())
    } else {
        ("library".to_string(), image.clone())
    };

    let url = format!(
        "https://hub.docker.com/v2/repositories/{}/{}/tags?page_size=20&ordering=last_updated",
        urlencoding::encode(&namespace),
        urlencoding::encode(&repo),
    );

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("{e}"))?;

    let resp = client
        .get(&url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| format!("Failed to fetch tags: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Docker Hub returned {}", resp.status()));
    }

    let body: serde_json::Value = resp.json().await.map_err(|e| format!("{e}"))?;

    let tags: Vec<String> = body
        .get("results")
        .and_then(|r| r.as_array())
        .map(|results| {
            results
                .iter()
                .filter_map(|entry| entry.get("name").and_then(|n| n.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();

    Ok(tags)
}

// --- Gateway ---

#[tauri::command]
pub async fn gateway_status() -> Result<serde_json::Value, String> {
    get_json("/gateway/status").await
}

#[tauri::command]
pub async fn gateway_start() -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = authed_client_with_timeout(120)
        .post(format!("{base}/gateway/start"))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.daemon_json().await
}

#[tauri::command]
pub async fn gateway_stop() -> Result<(), String> {
    post_empty("/gateway/stop").await
}

#[tauri::command]
pub async fn gateway_list_routes() -> Result<serde_json::Value, String> {
    get_json("/gateway/routes").await
}

#[tauri::command]
pub async fn gateway_add_route(
    hostname: String,
    container_name: String,
    port: u16,
    path: Option<String>,
    presentation: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/gateway/routes"))
        .json(&serde_json::json!({
            "hostname": hostname,
            "container_name": container_name,
            "port": port,
            "path": path,
            // `Value::default()` is `Null`, and the daemon takes a struct here, so
            // a caller that sends no presentation (Expose does not) has to become
            // an empty object rather than null.
            "presentation": presentation.unwrap_or_else(|| serde_json::json!({})),
        }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    resp.daemon_json().await
}

#[tauri::command]
pub async fn gateway_remove_route(hostname: String) -> Result<(), String> {
    delete(&format!("/gateway/routes/{}", urlencoding::encode(&hostname))).await
}

#[tauri::command]
pub async fn gateway_update_route(
    hostname: String,
    container_name: String,
    port: u16,
    enabled: bool,
    presentation: Option<serde_json::Value>,
) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .put(format!("{base}/gateway/routes/{}", urlencoding::encode(&hostname)))
        .json(&serde_json::json!({
            "container_name": container_name,
            "port": port,
            "enabled": enabled,
            "presentation": presentation,
        }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn gateway_check_ports(http_port: Option<u16>, https_port: Option<u16>) -> Result<serde_json::Value, String> {
    let hp = http_port.unwrap_or(80);
    let hp2 = https_port.unwrap_or(443);
    get_json(&format!("/gateway/port-check?http_port={hp}&https_port={hp2}")).await
}

#[tauri::command]
pub async fn gateway_get_config() -> Result<serde_json::Value, String> {
    get_json("/gateway/config").await
}

#[tauri::command]
pub async fn gateway_update_config(
    domain: String,
    http_port: u16,
    https_port: u16,
    tls_mode: String,
    custom_cert: Option<String>,
    custom_key: Option<String>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    // Saving recreates a running gateway, which can take a moment.
    let resp = authed_client_with_timeout(120)
        .put(format!("{base}/gateway/config"))
        .json(&serde_json::json!({
            "domain": domain,
            "http_port": http_port,
            "https_port": https_port,
            "tls_mode": tls_mode,
            "custom_cert": custom_cert,
            "custom_key": custom_key,
        }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    resp.daemon_json().await
}

#[tauri::command]
pub async fn gateway_get_links() -> Result<serde_json::Value, String> {
    get_json("/gateway/links").await
}

#[tauri::command]
pub async fn gateway_update_links(links: serde_json::Value) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .put(format!("{base}/gateway/links"))
        .json(&links)
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn gateway_dismiss_suggestion(key: String) -> Result<(), String> {
    let base = daemon_url();
    let resp = client()
        .post(format!("{base}/gateway/dismiss-suggestion"))
        .json(&serde_json::json!({ "key": key }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    if resp.status().is_success() {
        Ok(())
    } else {
        Err(daemon_error(resp).await)
    }
}

#[tauri::command]
pub async fn gateway_clear_dismissed() -> Result<(), String> {
    post_empty("/gateway/clear-dismissed").await
}

#[tauri::command]
pub async fn gateway_get_dismissed() -> Result<serde_json::Value, String> {
    get_json("/gateway/dismissed-suggestions").await
}

#[tauri::command]
pub async fn gateway_traefik_status() -> Result<serde_json::Value, String> {
    get_json("/gateway/traefik-status").await
}

#[tauri::command]
pub async fn gateway_set_traefik_mode(
    mode: String,
    traefik_http_port: Option<u16>,
    traefik_https_port: Option<u16>,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let resp = client()
        .put(format!("{base}/gateway/traefik-mode"))
        .json(&serde_json::json!({
            "mode": mode,
            "traefik_http_port": traefik_http_port,
            "traefik_https_port": traefik_https_port,
        }))
        .send()
        .await
        .map_err(|e| format!("Daemon connection failed: {e}"))?;
    if resp.status().is_success() {
        resp.daemon_json().await
    } else {
        Err(daemon_error(resp).await)
    }
}

// --- Worktree dev instances ---

/// Call the daemon's `/dev/*` API. One command instead of one per endpoint;
/// the path is restricted to `/dev/` so it can't reach anything else.
#[tauri::command]
pub async fn dev_api(
    method: String,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    if !path.starts_with("/dev/") || path.contains("..") {
        return Err("invalid dev API path".into());
    }
    daemon_call(&method, &path, body).await
}

/// Call the daemon's `/workspace` API, like `dev_api` for `/dev/`.
#[tauri::command]
pub async fn workspace_api(
    method: String,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    if !(path == "/workspace" || path.starts_with("/workspace/")) || path.contains("..") {
        return Err("invalid workspace API path".into());
    }
    daemon_call(&method, &path, body).await
}

/// The Databases page's calls: everything under /databases.
#[tauri::command]
pub async fn databases_api(
    method: String,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let route = path.split('?').next().unwrap_or(&path);
    if !(route == "/databases" || route.starts_with("/databases/")) || path.contains("..") {
        return Err("invalid databases API path".into());
    }
    // Copying, restoring, dumping or seeding a large database takes minutes.
    let long = method == "POST"
        && ["/import", "/restore", "/snapshots", "/reset"]
            .iter()
            .any(|s| route.ends_with(s));
    daemon_call_with_timeout(&method, &path, body, if long { 3600 } else { 120 }).await
}

/// What Orca would start from a folder: compose files, services, profiles,
/// orca.yaml, git, and the stack already running from it.
#[tauri::command]
pub async fn inspect_folder(path: String) -> Result<serde_json::Value, String> {
    daemon_call("POST", "/folders/inspect", Some(serde_json::json!({ "path": path }))).await
}

/// Write a first compose.yaml into a folder that has none. Never overwrites.
#[tauri::command]
pub async fn create_compose_in_folder(path: String, content: String) -> Result<serde_json::Value, String> {
    daemon_call(
        "POST",
        "/folders/compose",
        Some(serde_json::json!({ "path": path, "content": content })),
    )
    .await
}

/// Set variables in a folder's `.env` (the ones its compose file requires).
#[tauri::command]
pub async fn set_folder_env(
    path: String,
    values: std::collections::BTreeMap<String, String>,
) -> Result<serde_json::Value, String> {
    daemon_call(
        "POST",
        "/folders/env",
        Some(serde_json::json!({ "path": path, "values": values })),
    )
    .await
}

/// One request to the daemon API with a JSON body; errors carry its message.
async fn daemon_call(method: &str, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
    // Long timeout: plans run `docker compose config`, which can be slow.
    daemon_call_with_timeout(method, path, body, 120).await
}

async fn daemon_call_with_timeout(
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
    secs: u64,
) -> Result<serde_json::Value, String> {
    let base = daemon_url();
    let url = format!("{base}{path}");
    let c = authed_client_with_timeout(secs);
    let req = match method {
        "GET" => c.get(&url),
        "POST" => c.post(&url),
        "PUT" => c.put(&url),
        "DELETE" => c.delete(&url),
        _ => return Err(format!("unsupported method {method}")),
    };
    let req = match body {
        Some(b) => req.json(&b),
        None => req,
    };
    let resp = req.send().await.map_err(|e| format!("Daemon connection failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(daemon_error(resp).await);
    }
    let text = resp.text().await.unwrap_or_default();
    Ok(if text.trim().is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text))
    })
}

/// Native folder picker. Returns `None` when cancelled.
#[tauri::command]
pub async fn pick_folder(app: tauri::AppHandle, title: Option<String>) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    let picked = tokio::task::spawn_blocking(move || {
        let mut d = app.dialog().file();
        if let Some(t) = title {
            d = d.set_title(t);
        }
        d.blocking_pick_folder()
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(picked
        .and_then(|p| p.into_path().ok())
        .map(|p| p.to_string_lossy().to_string()))
}

/// A terminal or editor that can open a folder, found on this computer.
#[derive(serde::Serialize)]
pub struct FolderApp {
    id: &'static str,
    label: &'static str,
    kind: &'static str,
}

/// (id, label, kind, macOS app name, command on PATH)
const FOLDER_APPS: &[(&str, &str, &str, &str, &str)] = &[
    ("vscode", "VS Code", "editor", "Visual Studio Code", "code"),
    ("cursor", "Cursor", "editor", "Cursor", "cursor"),
    ("zed", "Zed", "editor", "Zed", "zed"),
    ("windsurf", "Windsurf", "editor", "Windsurf", "windsurf"),
    ("idea", "IntelliJ IDEA", "editor", "IntelliJ IDEA", "idea"),
    ("phpstorm", "PhpStorm", "editor", "PhpStorm", "phpstorm"),
    ("ghostty", "Ghostty", "terminal", "Ghostty", "ghostty"),
    ("iterm", "iTerm", "terminal", "iTerm", ""),
    ("warp", "Warp", "terminal", "Warp", ""),
    ("terminal", "Terminal", "terminal", "Terminal", ""),
];

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn on_path(cmd: &str) -> bool {
    if cmd.is_empty() {
        return false;
    }
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{cmd}.cmd"), format!("{cmd}.exe")]
    } else {
        vec![cmd.to_string()]
    };
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| names.iter().any(|n| d.join(n).is_file())))
        .unwrap_or(false)
}

/// Whether an app from FOLDER_APPS is installed.
#[cfg(target_os = "macos")]
fn installed(mac_name: &str, _cmd: &str) -> bool {
    let name = mac_name;
    let home = std::env::var("HOME").unwrap_or_default();
    [
        format!("/Applications/{name}.app"),
        format!("/System/Applications/Utilities/{name}.app"),
        format!("{home}/Applications/{name}.app"),
    ]
    .iter()
    .any(|p| std::path::Path::new(p).exists())
}

#[cfg(not(target_os = "macos"))]
fn installed(_mac_name: &str, cmd: &str) -> bool {
    on_path(cmd)
}

/// Editors and terminals on this computer that can open a project folder.
#[tauri::command]
pub async fn folder_apps() -> Vec<FolderApp> {
    #[allow(unused_mut)]
    let mut out: Vec<FolderApp> = FOLDER_APPS
        .iter()
        .filter(|(_, _, _, app, cmd)| installed(app, cmd))
        .map(|(id, label, kind, _, _)| FolderApp { id, label, kind })
        .collect();
    // Every Linux and Windows desktop has some terminal.
    #[cfg(not(target_os = "macos"))]
    if !out.iter().any(|a| a.kind == "terminal") {
        out.push(FolderApp {
            id: "terminal",
            label: "Terminal",
            kind: "terminal",
        });
    }
    out
}

/// Open a project folder in an editor or terminal from `folder_apps`.
#[tauri::command]
pub async fn open_folder_in(path: String, app: String) -> Result<(), String> {
    let p = std::path::Path::new(&path);
    if !p.is_absolute() || !p.is_dir() {
        return Err(format!("{path} is not a folder on this computer"));
    }
    let (_, label, kind, mac_name, cmd) = FOLDER_APPS
        .iter()
        .find(|a| a.0 == app)
        .copied()
        .ok_or_else(|| format!("unknown app {app}"))?;
    let fail = |e: std::io::Error| format!("Could not open {label}: {e}");
    #[cfg(target_os = "macos")]
    {
        let _ = (kind, cmd);
        std::process::Command::new("open")
            .args(["-a", mac_name])
            .arg(p)
            .spawn()
            .map_err(fail)?;
    }
    #[cfg(target_os = "windows")]
    {
        let _ = mac_name;
        // These launchers go through cmd.exe (code.cmd and friends), which
        // would read &, |, ^, % and the like in a folder name as commands.
        if path.chars().any(|c| "&|^%<>!;\"()".contains(c)) {
            return Err(format!(
                "Orca can't open {path} in another app because its name contains special characters. Open it from File Explorer."
            ));
        }
        if kind == "terminal" {
            if on_path("wt") {
                std::process::Command::new("wt")
                    .arg("-d")
                    .arg(p)
                    .spawn()
                    .map_err(fail)?;
            } else {
                std::process::Command::new("cmd")
                    .args(["/C", "start", "cmd", "/K", "cd", "/d"])
                    .arg(p)
                    .spawn()
                    .map_err(fail)?;
            }
        } else {
            std::process::Command::new("cmd")
                .args(["/C", cmd])
                .arg(p)
                .spawn()
                .map_err(fail)?;
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = mac_name;
        if kind == "terminal" && app == "terminal" {
            // The desktop's own terminal, started in the folder.
            let candidates = [
                "x-terminal-emulator",
                "gnome-terminal",
                "konsole",
                "kitty",
                "alacritty",
                "xterm",
            ];
            let term = candidates.iter().find(|c| on_path(c)).ok_or("No terminal found")?;
            std::process::Command::new(term).current_dir(p).spawn().map_err(fail)?;
        } else if kind == "terminal" {
            std::process::Command::new(cmd).current_dir(p).spawn().map_err(fail)?;
        } else {
            std::process::Command::new(cmd).arg(p).spawn().map_err(fail)?;
        }
    }
    Ok(())
}

/// Open a folder in the system file manager.
#[tauri::command]
pub async fn reveal_path(path: String) -> Result<(), String> {
    let p = std::path::Path::new(&path);
    if !p.is_absolute() || !p.is_dir() {
        return Err(format!("{path} is not a folder"));
    }
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(target_os = "windows")]
    let mut cmd = std::process::Command::new("explorer");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(p).spawn().map_err(|e| format!("could not open {path}: {e}"))?;
    Ok(())
}

/// Running worktree instances for the tray menu: (label, urls).
pub(crate) async fn running_instances_for_tray() -> Vec<(String, Vec<String>)> {
    let Ok(projects) = get_json::<serde_json::Value>("/dev/projects").await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in projects.as_array().into_iter().flatten() {
        let project = p["id"].as_str().unwrap_or_default();
        for i in p["instances"].as_array().into_iter().flatten() {
            let status = i["status"].as_str().unwrap_or_default();
            if status != "running" && status != "partial" {
                continue;
            }
            let mut urls: Vec<String> = i["routes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    let base = r["url"].as_str()?;
                    let path = r["path"]
                        .as_str()
                        .unwrap_or("")
                        .trim_end_matches('*')
                        .trim_end_matches('/');
                    Some(format!("{base}{path}"))
                })
                .collect();
            urls.sort();
            urls.dedup();
            out.push((format!("{} · {project}", i["name"].as_str().unwrap_or_default()), urls));
        }
    }
    out
}

/// The tray menu's text in the GUI's language, keyed by its English text.
#[tauri::command]
pub fn set_tray_labels(app: tauri::AppHandle, labels: std::collections::HashMap<String, String>) {
    crate::tray::set_labels(&app, labels);
}

#[cfg(test)]
mod daemon_error_tests {
    use super::daemon_error_text;
    use reqwest::StatusCode;

    #[test]
    fn shows_the_error_field_not_the_json() {
        let body = r#"{"error":"Starting web failed:\nport is already allocated"}"#;
        assert_eq!(
            daemon_error_text(StatusCode::BAD_REQUEST, body),
            "Starting web failed:\nport is already allocated"
        );
    }

    #[test]
    fn falls_back_to_the_text_then_the_status() {
        assert_eq!(
            daemon_error_text(StatusCode::BAD_GATEWAY, " upstream down \n"),
            "upstream down"
        );
        assert_eq!(
            daemon_error_text(StatusCode::BAD_REQUEST, r#"{"message":"x"}"#),
            r#"{"message":"x"}"#
        );
        assert_eq!(
            daemon_error_text(StatusCode::INTERNAL_SERVER_ERROR, ""),
            "Request failed (500 Internal Server Error)"
        );
    }
}
