//! Writing Orca's config from the app. The local daemon holds the config in
//! memory and saves it whole, so while it runs, changes go through its API
//! (`PATCH /api/v1/config`) and land in its copy. Without it, the file is
//! changed directly, under the config lock (`OrcaConfig::update`).
//!
//! Always the local daemon, also while a remote host is active: the config
//! file is this machine's.

use orca_core::config::{ConfigPatch, OrcaConfig};

pub async fn apply(patch: ConfigPatch) -> Result<(), String> {
    let token = OrcaConfig::load().ok().and_then(|c| c.api_token);
    if let Some(token) = token {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|e| e.to_string())?;
        let url = format!("http://127.0.0.1:{}/api/v1/config", crate::daemon::PORT);
        match http.patch(url).bearer_auth(token).json(&patch).send().await {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            // A daemon from before this route: the file, as before.
            Ok(resp) if matches!(resp.status().as_u16(), 404 | 405) => {}
            Ok(resp) => {
                let status = resp.status();
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                return Err(body
                    .get("error")
                    .and_then(|e| e.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Saving the setting failed ({status})")));
            }
            // Not running. Writing the file is safe even if it is, only
            // slow: its saves merge what changed in the file.
            Err(e) if e.is_connect() || e.is_timeout() => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    tokio::task::spawn_blocking(move || OrcaConfig::update(|cfg| patch.apply(cfg)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}
