//! Writing Orca's config from the CLI. A running daemon holds the config in
//! memory, so changes go through its API (`PATCH /api/v1/config`) and land
//! in its copy. Without one, the file is changed directly, under the config
//! lock (`OrcaConfig::update`).
//!
//! Always this machine's daemon: the config file is this machine's, even
//! when `--daemon-url` points the other commands elsewhere.

use orca_core::config::{ConfigPatch, OrcaConfig};

const LOCAL_DAEMON: &str = "http://127.0.0.1:9477";

pub async fn apply(daemon_url: &str, token: Option<String>, patch: ConfigPatch) -> anyhow::Result<()> {
    let (base, token) = if is_loopback(daemon_url) {
        (daemon_url.trim_end_matches('/').to_string(), token)
    } else {
        (LOCAL_DAEMON.to_string(), None)
    };
    let token = token.or_else(|| OrcaConfig::load().ok().and_then(|c| c.api_token));

    if let Some(token) = token {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(15))
            .build()?;
        match http
            .patch(format!("{base}/api/v1/config"))
            .bearer_auth(token)
            .json(&patch)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            // A daemon from before this route: the file, as before.
            Ok(resp) if matches!(resp.status().as_u16(), 404 | 405) => {}
            Ok(resp) => {
                let status = resp.status();
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                let msg = body
                    .get("error")
                    .and_then(|e| e.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("the daemon answered {status}"));
                anyhow::bail!("{msg}");
            }
            // Not running. Writing the file is safe even if it is, only
            // slow: its saves merge what changed in the file.
            Err(e) if e.is_connect() || e.is_timeout() => {}
            Err(e) => return Err(e.into()),
        }
    }

    tokio::task::spawn_blocking(move || OrcaConfig::update(|cfg| patch.apply(cfg))).await??;
    Ok(())
}

fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .is_some_and(|h| matches!(h.as_str(), "127.0.0.1" | "localhost" | "[::1]" | "::1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_daemons_get_this_machines_config() {
        assert!(is_loopback("http://127.0.0.1:9477"));
        assert!(is_loopback("http://localhost:9000/"));
        assert!(is_loopback("http://[::1]:9477"));
        assert!(!is_loopback("https://prod.example.com:9477"));
        assert!(!is_loopback("not a url"));
    }
}
