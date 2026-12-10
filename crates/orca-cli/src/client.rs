//! HTTP client for talking to the Orca daemon.

use serde::Deserialize;

/// Percent-encode a single URL path segment. Use this instead of
/// interpolating user-supplied names directly into request paths so names
/// containing `/`, `?`, `#`, spaces, etc. can't fabricate unrelated paths.
fn encode_segment(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

pub struct DaemonClient {
    base_url: String,
    http: reqwest::Client,
}

#[derive(Debug, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

#[derive(Debug, Deserialize)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub ports: Vec<PortMapping>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct PortMapping {
    pub host_port: u16,
    pub container_port: u16,
    pub protocol: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct Image {
    pub id: String,
    pub repo_tags: Vec<String>,
    pub size_bytes: u64,
    pub created_at: String,
}

#[derive(Debug, Deserialize)]
pub struct PruneResult {
    pub images_deleted: Vec<String>,
    pub space_reclaimed: u64,
}

#[derive(Debug, Deserialize)]
pub struct ComposeProject {
    pub name: String,
    pub status: String,
    pub services: Vec<ComposeService>,
    pub working_dir: Option<String>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ComposeService {
    pub name: String,
    pub container_name: String,
    pub image: String,
    pub state: String,
}

#[derive(Debug, Deserialize)]
pub struct ClusterStatus {
    pub enabled: bool,
    pub running: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub installed: bool,
    pub version: Option<String>,
    pub node_name: Option<String>,
    pub node_status: Option<String>,
    pub pods_running: u32,
    pub pods_total: u32,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct MachineInfo {
    pub name: String,
    pub state: String,
    pub config: MachineConfig,
    pub backend: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct MachineConfig {
    pub name: String,
    pub cpus: u32,
    pub memory_mb: u64,
    pub disk_gb: u64,
    pub runtime: String,
}

#[derive(Debug, Deserialize)]
pub struct ExecResult {
    pub exit_code: i32,
    pub output: String,
}

impl DaemonClient {
    /// Create a new client. If `token` is provided it will be used for auth;
    /// otherwise the token is read from the Orca config file.
    pub fn new(base_url: &str, token: Option<String>) -> anyhow::Result<Self> {
        let token = token.or_else(|| orca_core::config::OrcaConfig::load().ok().and_then(|c| c.api_token));

        let mut headers = reqwest::header::HeaderMap::new();
        match token {
            Some(t) => {
                let val = reqwest::header::HeaderValue::from_str(&format!("Bearer {t}"))
                    .map_err(|e| anyhow::anyhow!("API token contains invalid header characters: {e}"))?;
                headers.insert(reqwest::header::AUTHORIZATION, val);
            }
            None => {
                eprintln!("warning: no API token found in config or ORCA_TOKEN env. Requests will be unauthenticated.");
            }
        }

        let http = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .map_err(|e| anyhow::anyhow!("failed to build HTTP client: {e}"))?;

        Ok(Self {
            base_url: base_url.to_string(),
            http,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1{}", self.base_url, path)
    }

    // --- Generic JSON (used by the dev-instance commands) ---

    pub async fn get_value(&self, path: &str) -> anyhow::Result<serde_json::Value> {
        let resp = self.http.get(self.url(path)).send().await.map_err(connect_err)?;
        json_or_error(resp).await
    }

    pub async fn post_value(&self, path: &str, body: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let resp = self
            .http
            .post(self.url(path))
            .json(body)
            .send()
            .await
            .map_err(connect_err)?;
        json_or_error(resp).await
    }

    pub async fn put_value(&self, path: &str, body: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        let resp = self
            .http
            .put(self.url(path))
            .json(body)
            .send()
            .await
            .map_err(connect_err)?;
        json_or_error(resp).await
    }

    pub async fn delete_path(&self, path: &str) -> anyhow::Result<()> {
        let resp = self.http.delete(self.url(path)).send().await.map_err(connect_err)?;
        if resp.status().is_success() {
            return Ok(());
        }
        json_or_error(resp).await.map(|_| ())
    }

    /// The daemon's support bundle (a zip). Gathering can take a while
    /// when the engine or the VM is slow to answer.
    pub async fn diagnostics(&self, client: &str) -> anyhow::Result<Vec<u8>> {
        let resp = self
            .http
            .get(self.url(&format!("/system/diagnostics?client={}", urlencoding::encode(client))))
            .timeout(std::time::Duration::from_secs(180))
            .send()
            .await
            .map_err(connect_err)?;
        let resp = check_status(resp).await?;
        Ok(resp.bytes().await?.to_vec())
    }

    // --- Health ---

    pub async fn health(&self) -> anyhow::Result<HealthResponse> {
        let resp = self.http.get(self.url("/health")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    // --- Containers ---

    pub async fn list_containers(&self) -> anyhow::Result<Vec<Container>> {
        let resp = self.http.get(self.url("/containers")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    pub async fn start_container(&self, id: &str) -> anyhow::Result<()> {
        let resp = self
            .http
            .post(self.url(&format!("/containers/{}/start", encode_segment(id))))
            .send()
            .await?;
        check_status(resp).await?;
        Ok(())
    }

    pub async fn stop_container(&self, id: &str) -> anyhow::Result<()> {
        let resp = self
            .http
            .post(self.url(&format!("/containers/{}/stop", encode_segment(id))))
            .send()
            .await?;
        check_status(resp).await?;
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn remove_container(&self, id: &str) -> anyhow::Result<()> {
        let resp = self
            .http
            .delete(self.url(&format!("/containers/{}", encode_segment(id))))
            .send()
            .await?;
        check_status(resp).await?;
        Ok(())
    }

    pub async fn container_logs(&self, id: &str, tail: Option<u32>) -> anyhow::Result<Vec<String>> {
        let mut url = format!(
            "{}/api/v1/containers/{}/logs?follow=false",
            self.base_url,
            encode_segment(id)
        );
        if let Some(n) = tail {
            url.push_str(&format!("&tail={n}"));
        }
        let resp = self.http.get(&url).send().await?;
        let resp = check_status(resp).await?;
        // The logs endpoint is SSE — read the body as text and extract data lines.
        let body = resp.text().await?;
        let lines: Vec<String> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|s| s.to_string())
            .collect();
        Ok(lines)
    }

    pub async fn exec_container(&self, id: &str, command: Vec<String>) -> anyhow::Result<ExecResult> {
        let resp = self
            .http
            .post(self.url(&format!("/containers/{}/exec", encode_segment(id))))
            .json(&serde_json::json!({ "command": command }))
            .send()
            .await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    // --- Images ---

    pub async fn list_images(&self) -> anyhow::Result<Vec<Image>> {
        let resp = self.http.get(self.url("/images")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    pub async fn pull_image(&self, reference: &str) -> anyhow::Result<String> {
        let resp = self
            .http
            .post(self.url("/images/pull"))
            .json(&serde_json::json!({ "reference": reference }))
            .send()
            .await?;
        let resp = check_status(resp).await?;
        // SSE stream — collect all progress lines and return final body
        Ok(resp.text().await?)
    }

    pub async fn remove_image(&self, id: &str) -> anyhow::Result<()> {
        let resp = self
            .http
            .delete(self.url(&format!("/images/{}", encode_segment(id))))
            .send()
            .await?;
        check_status(resp).await?;
        Ok(())
    }

    pub async fn prune_images(&self) -> anyhow::Result<PruneResult> {
        let resp = self.http.post(self.url("/images/prune")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    // --- Stacks ---

    pub async fn list_stacks(&self) -> anyhow::Result<Vec<ComposeProject>> {
        let resp = self.http.get(self.url("/stacks")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    /// Start a stack. A failed `compose up` is an error carrying Compose's
    /// reason; the body lists the orca.yaml hooks that ran.
    pub async fn stack_up(&self, name: &str) -> anyhow::Result<serde_json::Value> {
        let resp = self
            .http
            .post(self.url(&format!("/stacks/{}/up", encode_segment(name))))
            .send()
            .await
            .map_err(connect_err)?;
        json_or_error(resp).await
    }

    pub async fn stack_down(&self, name: &str) -> anyhow::Result<()> {
        let resp = self
            .http
            .post(self.url(&format!("/stacks/{}/down", encode_segment(name))))
            .send()
            .await?;
        check_status(resp).await?;
        Ok(())
    }

    // --- Kubernetes ---

    pub async fn k8s_status(&self) -> anyhow::Result<ClusterStatus> {
        let resp = self.http.get(self.url("/k8s/status")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    pub async fn k8s_enable(&self) -> anyhow::Result<()> {
        let resp = self.http.post(self.url("/k8s/enable")).send().await?;
        check_status(resp).await?;
        Ok(())
    }

    pub async fn k8s_disable(&self) -> anyhow::Result<()> {
        let resp = self.http.post(self.url("/k8s/disable")).send().await?;
        check_status(resp).await?;
        Ok(())
    }

    pub async fn k8s_get_runtime(&self) -> anyhow::Result<String> {
        let resp = self.http.get(self.url("/k8s/runtime")).send().await?;
        let resp = check_status(resp).await?;
        let body: serde_json::Value = resp.json().await?;
        Ok(body
            .get("runtime")
            .and_then(|v| v.as_str())
            .unwrap_or("docker")
            .to_string())
    }

    pub async fn k8s_set_runtime(&self, runtime: &str) -> anyhow::Result<()> {
        let resp = self
            .http
            .put(self.url("/k8s/runtime"))
            .json(&serde_json::json!({ "runtime": runtime }))
            .send()
            .await?;
        check_status(resp).await?;
        Ok(())
    }

    // --- Machines ---

    pub async fn list_machines(&self) -> anyhow::Result<Vec<MachineInfo>> {
        let resp = self.http.get(self.url("/machines")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    // --- Gateway ---

    pub async fn gateway_status(&self) -> anyhow::Result<serde_json::Value> {
        let resp = self.http.get(self.url("/gateway/status")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    pub async fn gateway_start(&self) -> anyhow::Result<serde_json::Value> {
        let resp = self.http.post(self.url("/gateway/start")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    pub async fn gateway_stop(&self) -> anyhow::Result<()> {
        let resp = self.http.post(self.url("/gateway/stop")).send().await?;
        check_status(resp).await?;
        Ok(())
    }

    pub async fn gateway_routes(&self) -> anyhow::Result<Vec<serde_json::Value>> {
        let resp = self.http.get(self.url("/gateway/routes")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    pub async fn gateway_add_route(
        &self,
        hostname: &str,
        container: &str,
        port: u16,
    ) -> anyhow::Result<serde_json::Value> {
        let resp = self
            .http
            .post(self.url("/gateway/routes"))
            .json(&serde_json::json!({
                "hostname": hostname,
                "container_name": container,
                "port": port,
            }))
            .send()
            .await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    pub async fn gateway_remove_route(&self, hostname: &str) -> anyhow::Result<()> {
        let resp = self
            .http
            .delete(self.url(&format!("/gateway/routes/{}", encode_segment(hostname))))
            .send()
            .await?;
        check_status(resp).await?;
        Ok(())
    }

    pub async fn gateway_get_config(&self) -> anyhow::Result<serde_json::Value> {
        let resp = self.http.get(self.url("/gateway/config")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    pub async fn gateway_update_config(&self, config: &serde_json::Value) -> anyhow::Result<()> {
        let resp = self.http.put(self.url("/gateway/config")).json(config).send().await?;
        check_status(resp).await?;
        Ok(())
    }

    // --- CA ---

    pub async fn ca_certificate(&self) -> anyhow::Result<String> {
        // The /ca/certificate endpoint doesn't require auth and returns plain text PEM.
        let url = format!("{}/api/v1/ca/certificate", self.base_url);
        let resp = reqwest::Client::new().get(&url).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.text().await?)
    }

    pub async fn ca_info(&self) -> anyhow::Result<serde_json::Value> {
        let resp = self.http.get(self.url("/ca/info")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    // --- Templates ---

    pub async fn list_templates(&self) -> anyhow::Result<Vec<serde_json::Value>> {
        let resp = self.http.get(self.url("/templates")).send().await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    // --- Deploy ---

    pub async fn deploy_stack(&self, path: &str) -> anyhow::Result<serde_json::Value> {
        let resp = self
            .http
            .post(self.url("/stacks/deploy"))
            .json(&serde_json::json!({ "path": path }))
            .send()
            .await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }

    pub async fn deploy_template(&self, id: &str) -> anyhow::Result<serde_json::Value> {
        let resp = self
            .http
            .post(self.url(&format!("/templates/{}/deploy", encode_segment(id))))
            .json(&serde_json::json!({}))
            .send()
            .await?;
        let resp = check_status(resp).await?;
        Ok(resp.json().await?)
    }
}

fn connect_err(e: reqwest::Error) -> anyhow::Error {
    if e.is_connect() {
        anyhow::anyhow!("could not reach the Orca daemon; is Orca running?")
    } else {
        e.into()
    }
}

/// Parse a JSON body, turning `{"error": "..."}` responses into errors
/// that carry the daemon's own message.
async fn json_or_error(resp: reqwest::Response) -> anyhow::Result<serde_json::Value> {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let value: serde_json::Value = if text.trim().is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text.clone()))
    };
    if status.is_success() {
        return Ok(value);
    }
    let msg = value
        .get("error")
        .and_then(|e| e.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{} {}", status.as_u16(), status.canonical_reason().unwrap_or("error")));
    anyhow::bail!("{msg}")
}

/// Accept a 2xx response; anything else becomes an error carrying the
/// daemon's own message (its `{"error": "..."}` body, else the text).
async fn check_status(resp: reqwest::Response) -> anyhow::Result<reqwest::Response> {
    // Only accept 2xx. 1xx informational responses don't mean "success"
    // (e.g., 101 Switching Protocols leaves no usable body for us) — and
    // reqwest normally absorbs 100 Continue before we see it anyway.
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    anyhow::bail!("{}", error_message(status, &text))
}

/// The daemon's error text from a failed response: the `error` field of a
/// JSON body, else the body itself, else the status.
fn error_message(status: reqwest::StatusCode, text: &str) -> String {
    let from_json = serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string));
    match from_json {
        Some(msg) => msg,
        None if !text.trim().is_empty() => text.trim().to_string(),
        None => format!(
            "API request failed: {} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("Unknown")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::error_message;
    use reqwest::StatusCode;

    #[test]
    fn error_message_is_the_daemons_own() {
        let body = r#"{"error":"Starting web failed:\nno such image"}"#;
        assert_eq!(
            error_message(StatusCode::BAD_REQUEST, body),
            "Starting web failed:\nno such image"
        );
        assert_eq!(error_message(StatusCode::BAD_GATEWAY, "down\n"), "down");
        assert_eq!(
            error_message(StatusCode::UNAUTHORIZED, ""),
            "API request failed: 401 Unauthorized"
        );
    }
}
