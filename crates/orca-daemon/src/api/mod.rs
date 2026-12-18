// `collapsible_match` (new in clippy 1.95) suggests collapsing several
// `Message::Binary(data) => { if err { break } }` patterns into a match
// guard. The guard form is semantically wrong here — it would skip the
// state-changing write when the predicate is false — so allow the lint
// (for the WebSocket handlers in containers, kubernetes and tunnel).
#![allow(clippy::collapsible_match)]

//! The daemon's REST API. This module holds the auth check, `app()`,
//! `ApiError` and helpers several areas share; each area's handlers and
//! routes live in a submodule, and `routes()` merges them.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::IntoResponse,
};
use serde::Serialize;

use crate::state::AppState;

mod agent_routes;
mod ai;
mod builds;
mod ca;
mod containers;
mod deploy;
mod gateway_routes;
mod images;
mod kubernetes;
mod networks;
mod stacks;
mod system;
mod templates;
mod tunnel;
mod volumes;

pub(crate) use gateway_routes::build_k8s_proxy_routes;
pub(crate) use stacks::{
    COMPOSE_FILE_NAMES, compose_check, compose_ok, compose_project_name, deploy_folder, orca_yaml_compose_files,
    resolve_stack_dir, run_stack_hooks, run_stack_hooks_from,
};
pub(crate) use system::{SHUTDOWN, other_engine, system_health_report};
pub(crate) use templates::{DeployTemplateOverrides, deploy as deploy_template};

/// Simple API error that maps anyhow errors to JSON 500 responses by
/// default, or to an explicit status code when constructed via a helper
/// such as [`ApiError::bad_request`].
///
/// The struct stores the status alongside the error. The original
/// tuple-like `ApiError(anyhow::Error)` construction sites are preserved
/// through `From<anyhow::Error>`; callers that want a specific status
/// code should use the helper constructors instead.
pub(crate) struct ApiError {
    status: StatusCode,
    err: anyhow::Error,
}

#[allow(non_snake_case)]
fn ApiError(err: anyhow::Error) -> ApiError {
    ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        err,
    }
}

impl ApiError {
    pub(crate) fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            err: anyhow::anyhow!(msg.into()),
        }
    }

    /// 401: a sender that couldn't prove it may call this. Unlike a 500, a
    /// webhook sender treats it as final instead of retrying for days.
    pub(crate) fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            err: anyhow::anyhow!(msg.into()),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        #[derive(Serialize)]
        struct ErrorBody {
            error: String,
        }
        (
            self.status,
            Json(ErrorBody {
                error: self.err.to_string(),
            }),
        )
            .into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            err,
        }
    }
}

/// Authentication middleware. Checks for a valid Bearer token on all
/// routes except /health. Uses constant-time comparison to prevent
/// timing attacks.
pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Result<axum::response::Response, StatusCode> {
    // Allow health and CA certificate endpoints without auth
    if req.uri().path() == "/api/v1/health"
        || req.uri().path() == "/health"
        || req.uri().path() == "/api/v1/ca/certificate"
    {
        let mut response = next.run(req).await;
        response.headers_mut().insert(
            "x-orca-version",
            axum::http::HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
        );
        return Ok(response);
    }

    // Allow webhook endpoints — they validate via HMAC signature (GitHub) or
    // a shared token header (Docker Hub). Exact-match the specific paths to
    // avoid accidentally exempting future routes whose paths happen to
    // contain the substring "/webhooks/".
    let path = req.uri().path();
    if matches!(path, "/api/v1/webhooks/github" | "/api/v1/webhooks/dockerhub") {
        return Ok(next.run(req).await);
    }

    // Allow WebSocket endpoints — they do their own auth via a `token`
    // query-string parameter. We deliberately match specific route shapes
    // instead of a substring test; a plain `ends_with("/terminal")` would
    // also exempt any future endpoint whose path happens to end in the
    // same string (e.g. `/api/v1/something-malicious/terminal`).
    //
    // WARNING to future authors: if you add a new WS endpoint, register
    // its exact path here AND have the handler validate the `token`
    // query parameter before upgrading. Otherwise the new endpoint ships
    // unauthenticated.
    if is_ws_exempt(path) {
        return Ok(next.run(req).await);
    }

    let auth_header = req.headers().get("authorization").and_then(|v| v.to_str().ok());

    let provided_token = match auth_header {
        Some(h) if h.starts_with("Bearer ") => &h[7..],
        _ => return Err(StatusCode::UNAUTHORIZED),
    };

    // Constant-time comparison to prevent timing attacks. Fail-closed if
    // the configured token is ever empty — `ct_eq` on two empty slices
    // returns 1, which would otherwise let `Authorization: Bearer ` past
    // the check on any future regression in `ensure_token` or a hand-
    // edited config file.
    use subtle::ConstantTimeEq;
    let expected = state.api_token.as_bytes();
    let provided = provided_token.as_bytes();
    if expected.is_empty() || expected.len() != provided.len() || expected.ct_eq(provided).unwrap_u8() != 1 {
        return Err(StatusCode::UNAUTHORIZED);
    }

    let mut response = next.run(req).await;
    // Add daemon version header so the UI can detect version mismatches
    response.headers_mut().insert(
        "x-orca-version",
        axum::http::HeaderValue::from_static(env!("CARGO_PKG_VERSION")),
    );
    Ok(response)
}

/// The daemon's HTTP service: the API under /api/v1, behind the auth check.
/// `main` serves this; the tests below send requests to it.
pub fn app(state: Arc<AppState>) -> Router {
    Router::new()
        .nest("/api/v1", routes())
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(state, auth_middleware))
}

/// Whether `path` is one of the WebSocket routes that skip the bearer
/// check because their handler validates a `token` query parameter.
///
/// Matched segment by segment with exact counts: a prefix/suffix test such
/// as `starts_with("/api/v1/containers/") && ends_with("/terminal")` also
/// matched `/api/v1/containers/terminal`, which routes to
/// `/containers/{id}` (id "terminal") and so ran unauthenticated. Empty,
/// `.` and `..` segments never match.
fn is_ws_exempt(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/v1/") else {
        return false;
    };
    let segs: Vec<&str> = rest.split('/').collect();
    if segs.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return false;
    }
    matches!(
        segs.as_slice(),
        ["tunnel"]
            | ["k8s", "enable-stream"]
            | ["k8s", "port-forward", _, _, _]
            | ["containers", _, "terminal"]
            | ["k8s", "pods", _, _, "terminal"]
    )
}

/// The engine and Docker Desktop routes.
fn engine_routes() -> Router<Arc<AppState>> {
    crate::engine::routes()
}

/// Every API route, relative to /api/v1: the other daemon modules' routers
/// and one per area below.
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .merge(crate::dev::routes())
        .merge(crate::workspace::routes())
        .merge(crate::databases::routes())
        .merge(crate::config_api::routes())
        .merge(crate::update::routes())
        .merge(engine_routes())
        .merge(crate::diagnostics::routes())
        .merge(system::routes())
        .merge(containers::routes())
        .merge(images::routes())
        .merge(builds::routes())
        .merge(volumes::routes())
        .merge(networks::routes())
        .merge(stacks::routes())
        .merge(kubernetes::routes())
        .merge(tunnel::routes())
        .merge(deploy::routes())
        .merge(templates::routes())
        .merge(ai::routes())
        .merge(agent_routes::routes())
        .merge(gateway_routes::routes())
        .merge(ca::routes())
}

/// Ensure a helper image (e.g. alpine:latest) is available locally, pulling if needed.
async fn ensure_image(state: &Arc<AppState>, image: &str) -> Result<(), ApiError> {
    if state.rt().await.docker.inspect_image(image).await.is_ok() {
        return Ok(());
    }
    use bollard::image::CreateImageOptions;
    use futures::StreamExt;

    let (name, tag) = image.rsplit_once(':').unwrap_or((image, "latest"));
    let opts = CreateImageOptions {
        from_image: name,
        tag,
        ..Default::default()
    };
    let mut stream = state.rt().await.docker.create_image(Some(opts), None, None);
    while let Some(result) = stream.next().await {
        result.map_err(|e| anyhow::anyhow!("Failed to pull {image}: {e}"))?;
    }
    Ok(())
}

/// True if the IP address is a loopback, link-local, or RFC1918 private
/// range. Used to block SSRF attempts.
fn is_private_or_loopback(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                // CGNAT / carrier-grade NAT
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
                // 169.254.0.0/16 covers AWS metadata and general link-local
                || v4.octets()[0] == 169 && v4.octets()[1] == 254
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // IPv4-mapped: check the mapped address too
                || v6.to_ipv4_mapped().map(|v4| is_private_or_loopback(&std::net::IpAddr::V4(v4))).unwrap_or(false)
                // fc00::/7 (unique local) and fe80::/10 (link-local)
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Reject paths that could traverse outside a permitted area. The daemon
/// runs as the user, so a caller with the API token can in principle read
/// or write anything the user can; but we still refuse absolute paths that
/// look like they target sensitive locations and any path containing `..`
/// so that misuse is obvious and observable.
fn validate_user_file_path(p: &str, require_parent_exists: bool) -> anyhow::Result<std::path::PathBuf> {
    let pb = std::path::PathBuf::from(p);
    if p.is_empty() {
        anyhow::bail!("path is empty");
    }
    if p.contains("..") {
        anyhow::bail!("path must not contain '..'");
    }
    // Reject null bytes (which can confuse C APIs on some platforms).
    if p.bytes().any(|b| b == 0) {
        anyhow::bail!("path contains null bytes");
    }
    // Require an absolute path so intent is explicit.
    if !pb.is_absolute() {
        anyhow::bail!("path must be absolute");
    }
    // Disallow a small set of obviously-dangerous targets.
    let s = p.to_ascii_lowercase();
    let forbidden_prefixes = [
        "/etc/",
        "/root/",
        "/boot/",
        "/proc/",
        "/sys/",
        "/dev/",
        "/var/run/",
        "/var/lib/",
        "/usr/",
        "/bin/",
        "/sbin/",
    ];
    for pref in forbidden_prefixes {
        if s.starts_with(pref) {
            anyhow::bail!("path targets a restricted directory");
        }
    }
    if require_parent_exists
        && let Some(parent) = pb.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        anyhow::bail!("parent directory does not exist");
    }
    Ok(pb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_exemption_matches_only_the_websocket_routes() {
        for ok in [
            "/api/v1/tunnel",
            "/api/v1/k8s/enable-stream",
            "/api/v1/k8s/port-forward/default/web/80",
            "/api/v1/containers/abc123/terminal",
            "/api/v1/k8s/pods/default/web-0/terminal",
        ] {
            assert!(is_ws_exempt(ok), "{ok} should be exempt");
        }
        for bad in [
            // Routes to /containers/{id} with id "terminal".
            "/api/v1/containers/terminal",
            "/api/v1/containers//terminal",
            "/api/v1/containers/abc/extra/terminal",
            "/api/v1/containers/abc/terminal/",
            "/api/v1/containers/../terminal",
            "/api/v1/containers/./terminal",
            "/api/v1/k8s/pods/terminal",
            "/api/v1/k8s/pods/default/terminal",
            "/api/v1/k8s/pods/default/web/extra/terminal",
            "/api/v1/k8s/pods/../web/terminal",
            "/api/v1/k8s/pods/default/../terminal",
            "/api/v1/k8s/pods//web/terminal",
            "/api/v1/k8s/port-forward/default/web",
            "/api/v1/k8s/port-forward/default/web/80/x",
            "/api/v1/k8s/port-forward/../web/80",
            "/api/v1/tunnel/x",
            "/api/v1/something/terminal",
            "/api/v2/containers/abc/terminal",
            "/containers/abc/terminal",
            "",
        ] {
            assert!(!is_ws_exempt(bad), "{bad} should not be exempt");
        }
    }
}

/// The HTTP layer as clients see it: `app()` with auth, sent requests
/// in-process. No Docker: the state's engine client never connects.
#[cfg(test)]
mod http_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, header};
    use tower::ServiceExt;

    const TOKEN: &str = "test-token-0123456789";

    async fn send(req: Request<Body>) -> (StatusCode, serde_json::Value) {
        let resp = app(AppState::for_tests(TOKEN)).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, body)
    }

    fn get(path: &str, token: Option<&str>) -> Request<Body> {
        let mut req = Request::get(path);
        if let Some(t) = token {
            req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        req.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn health_needs_no_token() {
        let (status, body) = send(get("/api/v1/health", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn shutdown_needs_a_token_and_starts_the_shutdown() {
        let post = |token: Option<&str>| {
            let mut req = Request::post("/api/v1/system/shutdown");
            if let Some(t) = token {
                req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
            }
            req.body(Body::empty()).unwrap()
        };
        let (status, _) = send(post(None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = send(post(Some(TOKEN))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body["status"], "stopping");
        // What main's shutdown signal waits on is set.
        tokio::time::timeout(std::time::Duration::from_secs(1), SHUTDOWN.notified())
            .await
            .expect("the shutdown was signalled");
    }

    #[tokio::test]
    async fn a_container_or_pod_named_terminal_still_needs_a_token() {
        for path in [
            "/api/v1/containers/terminal",
            "/api/v1/k8s/pods/default/terminal",
            "/api/v1/containers//terminal",
        ] {
            let (status, _) = send(get(path, None)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} without a token");
            let del = Request::delete(path).body(Body::empty()).unwrap();
            let (status, _) = send(del).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "DELETE {path} without a token");
        }
    }

    #[tokio::test]
    async fn authenticated_routes_refuse_a_missing_or_wrong_token() {
        for path in ["/api/v1/containers", "/api/v1/stacks", "/api/v1/stacks/web/up"] {
            let (status, _) = send(get(path, None)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} without a token");
        }
        let (status, _) = send(get("/api/v1/containers", Some("not-the-token-012345"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let up = Request::post("/api/v1/stacks/web/up")
            .header(header::AUTHORIZATION, "Bearer ")
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(up).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_right_token_gets_through() {
        let (status, body) = send(get("/api/v1/health", Some(TOKEN))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ok");
    }

    fn compose_output(success: bool, stderr: &str) -> orca_core::compose::ComposeOutput {
        orca_core::compose::ComposeOutput {
            success,
            stdout: String::new(),
            stderr: stderr.to_string(),
            exit_code: if success { 0 } else { 1 },
        }
    }

    #[tokio::test]
    async fn a_failed_compose_command_is_a_400_with_its_reason() {
        assert!(compose_ok("Starting web", &compose_output(true, "")).is_ok());

        let stderr: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let resp = compose_ok("Starting web", &compose_output(false, &stderr))
            .unwrap_err()
            .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let error = body["error"].as_str().unwrap();
        // The last 20 lines, where Compose says why.
        assert!(error.starts_with("Starting web failed:\nline 11\n"), "{error}");
        assert!(error.ends_with("line 30"), "{error}");

        let silent = compose_check("Pulling images for web", &compose_output(false, "")).unwrap_err();
        assert_eq!(silent, "Pulling images for web failed:\nexit code 1");
    }
}
