//! `GET /api/v1/system/diagnostics`: Orca's support bundle, a zip. What
//! any process here can read (config redacted, logs, the VM, the OS, free
//! space; see `orca_core::diagnostics`) plus what only the daemon knows:
//! the engine, the containers, System Health and the workspace.
//!
//! `orca diagnose` and System Health's "Save diagnostics…" fetch it.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use orca_core::diagnostics::{Bundle, versions_text};
use orca_core::runtime::ContainerRuntime;
use serde::Deserialize;
use serde_json::Value;

use crate::api::ApiError;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/system/diagnostics", get(diagnostics))
}

#[derive(Deserialize)]
struct DiagnosticsQuery {
    /// Who asks, for the README: `Orca Desktop 0.74.6`, `orca CLI 0.74.6`.
    client: Option<String>,
}

/// How long each question to the engine may take: a stuck engine is a
/// reason to want the bundle, so it mustn't stop it.
const ENGINE_WAIT: Duration = Duration::from_secs(10);

async fn within<T, E: std::fmt::Display>(fut: impl Future<Output = Result<T, E>>) -> Result<T, String> {
    match tokio::time::timeout(ENGINE_WAIT, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("no answer in {}s", ENGINE_WAIT.as_secs())),
    }
}

async fn diagnostics(
    State(state): State<Arc<AppState>>,
    Query(q): Query<DiagnosticsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let client: String = q
        .client
        .as_deref()
        .unwrap_or("an API client")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let made_by = format!("{client}, through Orca's daemon");
    tracing::info!("Making a support bundle for {client}");

    let who = client.clone();
    let mut bundle = tokio::task::spawn_blocking(move || {
        let mut b = Bundle::new();
        b.gather_local(&who);
        b
    })
    .await
    .map_err(|e| anyhow::anyhow!("gathering failed: {e}"))?;

    let rt = state.rt().await;
    let engine = match within(rt.server_version()).await {
        Ok(v) => {
            bundle.add_json(
                "engine-version.json",
                "The engine's version (docker version)",
                &json(&v),
            );
            format!(
                "Docker {} (API {}, {}/{}, kernel {})",
                v.version.as_deref().unwrap_or("?"),
                v.api_version.as_deref().unwrap_or("?"),
                v.os.as_deref().unwrap_or("?"),
                v.arch.as_deref().unwrap_or("?"),
                v.kernel_version.as_deref().unwrap_or("?"),
            )
        }
        Err(e) => {
            bundle.note(format!("The engine's version: {e}"));
            format!("not reachable ({e})")
        }
    };
    bundle.add_text(
        "versions.txt",
        "Versions: who made this, Orca's daemon, the engine, the OS",
        versions_text(&client, env!("CARGO_PKG_VERSION"), &engine),
    );

    match within(rt.docker.info()).await {
        Ok(info) => bundle.add_json("docker-info.json", "The engine (docker info)", &json(&info)),
        Err(e) => bundle.note(format!("docker info: {e}")),
    }

    match within(rt.list_containers(true)).await {
        Ok(list) => {
            let list: Vec<Value> = list.iter().map(|c| container(json(c))).collect();
            bundle.add_json(
                "containers.json",
                "Every container: name, image, state, ports, mounts, why it stopped",
                &Value::Array(list),
            );
        }
        Err(e) => bundle.note(format!("The containers: {e}")),
    }

    let health = crate::api::system_health_report(&state, false).await;
    bundle.add_json(
        "system-health.json",
        "System Health: the engine's connection, disk usage, warnings",
        &json(&health),
    );

    match workspace(&state).await {
        Ok(ws) => bundle.add_json(
            "workspace.json",
            "The workspace and its projects' state, icons and logos left out",
            &ws,
        ),
        Err(e) => bundle.note(format!("The workspace: {e}")),
    }

    let zip = tokio::task::spawn_blocking(move || bundle.into_zip(&made_by))
        .await
        .map_err(|e| anyhow::anyhow!("zipping failed: {e}"))?;
    let disposition = format!("attachment; filename=\"{}\"", orca_core::diagnostics::file_name());
    Ok((
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        zip,
    ))
}

fn json(v: &impl serde::Serialize) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// A container without what can hold secrets: its environment, its
/// command and labels other than compose's.
fn container(mut c: Value) -> Value {
    if let Some(map) = c.as_object_mut() {
        map.remove("env");
        map.remove("command");
        if let Some(Value::Object(labels)) = map.get_mut("labels") {
            labels.retain(|k, _| k.starts_with("com.docker.compose."));
        }
    }
    c
}

/// `GET /workspace`'s answer.
async fn workspace(state: &Arc<AppState>) -> Result<Value, String> {
    let resp = crate::workspace::status(State(state.clone())).await.into_response();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if status.is_success() {
        Ok(v)
    } else {
        Err(v["error"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {status}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    /// The route answers with a zip, behind the API token, also when the
    /// engine doesn't answer (the test state's never does). Only reads
    /// this machine's config and logs.
    #[tokio::test]
    async fn the_bundle_is_a_zip_behind_the_token() {
        const TOKEN: &str = "test-token-0123456789";
        let send = |token: Option<&str>| {
            let mut req = Request::get("/api/v1/system/diagnostics?client=test");
            if let Some(t) = token {
                req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
            }
            crate::api::app(AppState::for_tests(TOKEN)).oneshot(req.body(Body::empty()).unwrap())
        };
        assert_eq!(send(None).await.unwrap().status(), StatusCode::UNAUTHORIZED);

        let resp = send(Some(TOKEN)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/zip");
        let disposition = resp.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .to_string();
        assert!(disposition.contains("orca-diagnose-"), "{disposition}");
        let zip = axum::body::to_bytes(resp.into_body(), 64 << 20).await.unwrap();
        assert_eq!(&zip[..4], b"PK\x03\x04");
        // README.txt comes first; it says the engine didn't answer.
        assert_eq!(&zip[30..40], b"README.txt");
    }

    #[test]
    fn a_container_keeps_no_environment_command_or_own_labels() {
        let c = container(serde_json::json!({
            "name": "web",
            "env": ["DATABASE_URL=postgres://u:pw@db/x"],
            "command": ["serve", "--token", "abc"],
            "labels": { "com.docker.compose.project": "shop", "traefik.http.routers.x.middlewares": "auth" }
        }));
        assert_eq!(c["name"], "web");
        assert!(c.get("env").is_none() && c.get("command").is_none());
        assert_eq!(c["labels"], serde_json::json!({ "com.docker.compose.project": "shop" }));
    }
}
