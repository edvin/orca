//! Kubernetes: the cluster's lifecycle and its resources, pod logs and terminals, Helm.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post, put},
};
use futures::{SinkExt, StreamExt as FuturesStreamExt};
use orca_core::kubernetes::K8sManager;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::state::AppState;

use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Kubernetes
        .route("/k8s/status", get(k8s_status))
        .route("/k8s/enable", post(k8s_enable))
        .route("/k8s/enable-stream", get(k8s_enable_ws))
        .route("/k8s/disable", post(k8s_disable))
        .route("/k8s/start", post(k8s_start))
        .route("/k8s/reset", post(k8s_reset))
        .route("/k8s/runtime", get(k8s_get_runtime).put(k8s_set_runtime))
        .route("/k8s/kubeconfig", get(k8s_kubeconfig))
        .route("/k8s/namespaces", get(k8s_namespaces))
        .route("/k8s/pods/{namespace}", get(k8s_pods))
        .route("/k8s/deployments/{namespace}", get(k8s_deployments))
        .route("/k8s/services/{namespace}", get(k8s_services))
        .route("/k8s/ingresses/{namespace}", get(k8s_ingresses))
        .route("/k8s/pvcs/{namespace}", get(k8s_pvcs).post(k8s_create_pvc))
        .route("/k8s/pvs", get(k8s_pvs))
        .route("/k8s/pods/{namespace}/{name}", delete(k8s_delete_pod))
        .route("/k8s/deployments/{namespace}/{name}/scale", post(k8s_scale))
        .route("/k8s/deployments/{namespace}/{name}/restart", post(k8s_restart))
        .route("/k8s/pvcs/{namespace}/{name}", delete(k8s_delete_pvc))
        .route("/k8s/pods/{namespace}/{name}/logs", get(k8s_pod_logs))
        .route("/k8s/jobs/{namespace}/{name}/logs", get(k8s_job_logs))
        .route("/k8s/apply", post(k8s_apply))
        .route("/k8s/yaml/{kind}/{namespace}/{name}", get(k8s_get_yaml))
        .route("/k8s/events/{namespace}", get(k8s_events))
        .route("/k8s/namespaces", post(k8s_create_namespace))
        .route("/k8s/namespaces/{name}", delete(k8s_delete_namespace))
        .route("/k8s/configmaps/{namespace}", get(k8s_configmaps))
        .route("/k8s/secrets/{namespace}", get(k8s_secrets).post(k8s_create_secret))
        .route(
            "/k8s/secrets/{namespace}/{name}",
            delete(k8s_delete_secret).put(k8s_update_secret),
        )
        .route("/k8s/metrics/{namespace}", get(k8s_pod_metrics))
        .route("/k8s/deployments/{namespace}/{name}/history", get(k8s_rollout_history))
        .route("/k8s/deployments/{namespace}/{name}/rollback", post(k8s_rollout_undo))
        .route("/k8s/helm/releases", get(k8s_helm_list))
        .route("/k8s/helm/uninstall", post(k8s_helm_uninstall))
        .route("/k8s/helm/available", get(k8s_helm_available))
        .route("/k8s/helm/install", post(k8s_helm_install))
        .route("/k8s/daemonsets/{namespace}", get(k8s_daemonsets))
        .route("/k8s/statefulsets/{namespace}", get(k8s_statefulsets))
        .route("/k8s/replicasets/{namespace}", get(k8s_replicasets))
        .route(
            "/k8s/statefulsets/{namespace}/{name}/scale",
            post(k8s_scale_statefulset),
        )
        .route(
            "/k8s/statefulsets/{namespace}/{name}/restart",
            post(k8s_restart_statefulset),
        )
        .route("/k8s/daemonsets/{namespace}/{name}", delete(k8s_delete_daemonset))
        .route("/k8s/statefulsets/{namespace}/{name}", delete(k8s_delete_statefulset))
        .route("/k8s/replicasets/{namespace}/{name}", delete(k8s_delete_replicaset))
        .route("/k8s/jobs/{namespace}", get(k8s_jobs))
        .route("/k8s/cronjobs/{namespace}", get(k8s_cronjobs))
        .route("/k8s/cronjobs/{namespace}/{name}/trigger", post(k8s_trigger_cronjob))
        .route("/k8s/jobs/{namespace}/{name}", delete(k8s_delete_job))
        .route("/k8s/cronjobs/{namespace}/{name}", delete(k8s_delete_cronjob))
        .route("/k8s/cronjobs/{namespace}/{name}/suspend", put(k8s_suspend_cronjob))
        .route("/k8s/hpas/{namespace}", get(k8s_hpas).post(k8s_create_hpa))
        .route("/k8s/hpas/{namespace}/{name}", delete(k8s_delete_hpa))
        .route("/k8s/network-policies/{namespace}", get(k8s_network_policies))
        .route(
            "/k8s/network-policies/{namespace}/{name}",
            delete(k8s_delete_network_policy),
        )
        .route("/k8s/storage-classes", get(k8s_storage_classes))
        .route("/k8s/crds", get(k8s_crds))
        .route("/k8s/pods/{namespace}/{name}/terminal", get(k8s_pod_terminal_ws))
}

// --- Kubernetes ---

async fn k8s_status(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    // Timeout prevents hanging when kubeconfig points to unreachable cluster
    match tokio::time::timeout(Duration::from_secs(10), state.k8s.status()).await {
        Ok(result) => Ok(Json(result?)),
        Err(_) => {
            tracing::warn!("K8s status timed out after 10s");
            Ok(Json(orca_core::kubernetes::ClusterStatus {
                enabled: false,
                running: false,
                installed: false,
                version: None,
                node_name: None,
                node_status: None,
                pods_running: 0,
                pods_total: 0,
                traefik_dashboard: None,
                error: Some("Kubernetes status check timed out".to_string()),
            }))
        }
    }
}

async fn k8s_enable(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let runtime = state.config.lock().await.kubernetes_runtime;
    let log = state.k8s.enable_with_progress(runtime).await?;
    Ok(Json(serde_json::json!({ "output": log })))
}

async fn k8s_enable_ws(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, StatusCode> {
    // Auth check (same as terminal WS). Reject if the configured token is
    // empty so a latent `ensure_token` regression never auth-bypasses.
    let token = params.get("token").map(|s| s.as_str()).unwrap_or("");
    use subtle::ConstantTimeEq;
    if state.api_token.is_empty()
        || state.api_token.len() != token.len()
        || state.api_token.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() != 1
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(ws.on_upgrade(move |socket| handle_k8s_enable(socket, state)))
}

async fn handle_k8s_enable(mut socket: WebSocket, state: Arc<AppState>) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(100);
    let k8s = state.k8s.clone();
    let runtime = state.config.lock().await.kubernetes_runtime;

    // Spawn the enable task
    tokio::spawn(async move {
        match k8s.enable_streaming(runtime, tx.clone()).await {
            Ok(_) => {
                let _ = tx.send("[DONE]".into()).await;
            }
            Err(e) => {
                for line in e.to_string().lines() {
                    let _ = tx.send(line.to_string()).await;
                }
                let _ = tx.send("[ERROR]".into()).await;
            }
        }
    });

    // Forward progress lines to WebSocket
    while let Some(line) = rx.recv().await {
        if socket.send(Message::Text(line.into())).await.is_err() {
            break;
        }
    }
    let _ = socket.close().await;
}

async fn k8s_disable(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    state.k8s.disable().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_start(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let runtime = state.config.lock().await.kubernetes_runtime;
    state.k8s.start(runtime).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_reset(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let runtime = state.config.lock().await.kubernetes_runtime;
    state.k8s.reset(runtime).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_get_runtime(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let runtime = state.config.lock().await.kubernetes_runtime;
    Ok(Json(serde_json::json!({ "runtime": runtime })))
}

#[derive(serde::Deserialize)]
struct SetK8sRuntimeRequest {
    runtime: orca_core::config::KubernetesRuntime,
}

async fn k8s_set_runtime(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SetK8sRuntimeRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    config.kubernetes_runtime = body.runtime;
    config
        .save()
        .map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
    // Note: takes effect on the next enable/reset; an already-installed k3s
    // keeps the runtime it was installed with until reset.
    Ok(Json(serde_json::json!({ "ok": true, "runtime": body.runtime })))
}

async fn k8s_kubeconfig(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let kubeconfig = state.k8s.kubeconfig().await?;
    Ok(Json(serde_json::json!({ "kubeconfig": kubeconfig })))
}

async fn k8s_namespaces(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let namespaces = state.k8s.list_namespaces().await?;
    Ok(Json(namespaces))
}

async fn k8s_pods(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let pods = state.k8s.list_pods(&namespace).await?;
    Ok(Json(pods))
}

async fn k8s_deployments(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let deployments = state.k8s.list_deployments(&namespace).await?;
    Ok(Json(deployments))
}

async fn k8s_services(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let services = state.k8s.list_services(&namespace).await?;
    Ok(Json(services))
}

async fn k8s_ingresses(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let ingresses = state.k8s.list_ingresses(&namespace).await?;
    Ok(Json(ingresses))
}

async fn k8s_pvcs(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let pvcs = state.k8s.list_pvcs(&namespace).await?;
    Ok(Json(pvcs))
}

async fn k8s_pvs(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let pvs = state.k8s.list_pvs().await?;
    Ok(Json(pvs))
}

async fn k8s_delete_pod(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_pod(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct ScaleRequest {
    replicas: u32,
}

async fn k8s_scale(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<ScaleRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.scale_deployment(&namespace, &name, body.replicas).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_restart(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.restart_deployment(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_delete_pvc(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_pvc(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct PodLogsQuery {
    container: Option<String>,
    tail: Option<u32>,
}

async fn k8s_pod_logs(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Query(query): Query<PodLogsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let logs = state
        .k8s
        .pod_logs(&namespace, &name, query.container.as_deref(), query.tail)
        .await?;
    Ok(Json(logs))
}

/// Logs of the newest pod of a Job.
async fn k8s_job_logs(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Query(query): Query<PodLogsQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let pod = state.k8s.job_pod(&namespace, &name).await?;
    let logs = state
        .k8s
        .pod_logs(&namespace, &pod, query.container.as_deref(), query.tail)
        .await?;
    Ok(Json(serde_json::json!({ "pod": pod, "lines": logs })))
}

#[derive(Deserialize)]
struct ApplyYamlRequest {
    yaml: String,
}

async fn k8s_apply(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ApplyYamlRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let output = state.k8s.apply_yaml(&body.yaml).await?;
    Ok(Json(serde_json::json!({ "output": output })))
}

async fn k8s_get_yaml(
    State(state): State<Arc<AppState>>,
    Path((kind, namespace, name)): Path<(String, String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let yaml = state.k8s.get_resource_yaml(&kind, &name, &namespace).await?;
    Ok(yaml)
}

async fn k8s_events(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let events = state.k8s.list_events(&namespace).await?;
    Ok(Json(events))
}

#[derive(Deserialize)]
struct CreateNamespaceRequest {
    name: String,
}

async fn k8s_create_namespace(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateNamespaceRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.create_namespace(&body.name).await?;
    Ok(StatusCode::CREATED)
}

async fn k8s_delete_namespace(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_namespace(&name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_configmaps(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let cms = state.k8s.list_configmaps(&namespace).await?;
    Ok(Json(cms))
}

async fn k8s_secrets(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let secrets = state.k8s.list_secrets(&namespace).await?;
    Ok(Json(secrets))
}

#[derive(Deserialize)]
struct CreateSecretRequest {
    name: String,
    data: HashMap<String, String>,
    #[serde(default)]
    secret_type: Option<String>,
}

async fn k8s_create_secret(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
    Json(body): Json<CreateSecretRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state
        .k8s
        .create_secret(&namespace, &body.name, body.data, body.secret_type.as_deref())
        .await?;
    Ok(StatusCode::CREATED)
}

async fn k8s_delete_secret(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_secret(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct UpdateSecretRequest {
    data: HashMap<String, String>,
}

async fn k8s_update_secret(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<UpdateSecretRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.update_secret(&namespace, &name, body.data).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct CreatePvcRequest {
    name: String,
    storage_class: String,
    size: String,
    access_modes: Vec<String>,
}

async fn k8s_create_pvc(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
    Json(body): Json<CreatePvcRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state
        .k8s
        .create_pvc(
            &namespace,
            &body.name,
            &body.storage_class,
            &body.size,
            body.access_modes,
        )
        .await?;
    Ok(StatusCode::CREATED)
}

async fn k8s_pod_metrics(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let metrics = state.k8s.list_pod_metrics(&namespace).await?;
    Ok(Json(metrics))
}

async fn k8s_rollout_history(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let history = state.k8s.rollout_history(&namespace, &name).await?;
    Ok(Json(history))
}

#[derive(Deserialize)]
struct RollbackRequest {
    revision: Option<u32>,
}

async fn k8s_rollout_undo(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<RollbackRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let result = state.k8s.rollout_undo(&namespace, &name, body.revision).await?;
    Ok(Json(serde_json::json!({ "output": result })))
}

// --- DaemonSets / StatefulSets / ReplicaSets ---

async fn k8s_daemonsets(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let items = state.k8s.list_daemonsets(&namespace).await?;
    Ok(Json(items))
}

async fn k8s_statefulsets(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let items = state.k8s.list_statefulsets(&namespace).await?;
    Ok(Json(items))
}

async fn k8s_replicasets(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let items = state.k8s.list_replicasets(&namespace).await?;
    Ok(Json(items))
}

async fn k8s_scale_statefulset(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<ScaleRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.scale_statefulset(&namespace, &name, body.replicas).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_restart_statefulset(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.restart_statefulset(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_delete_daemonset(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_daemonset(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_delete_statefulset(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_statefulset(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_delete_replicaset(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_replicaset(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

// --- Jobs / CronJobs ---

async fn k8s_jobs(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let jobs = state.k8s.list_jobs(&namespace).await?;
    Ok(Json(jobs))
}

async fn k8s_cronjobs(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let cronjobs = state.k8s.list_cronjobs(&namespace).await?;
    Ok(Json(cronjobs))
}

async fn k8s_trigger_cronjob(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let job_name = state.k8s.trigger_cronjob(&namespace, &name).await?;
    Ok(Json(serde_json::json!({ "job": job_name })))
}

async fn k8s_delete_job(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_job(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_delete_cronjob(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_cronjob(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct SuspendCronJobRequest {
    suspend: bool,
}

async fn k8s_suspend_cronjob(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Json(body): Json<SuspendCronJobRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.suspend_cronjob(&namespace, &name, body.suspend).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

// --- HPAs, Network Policies, Storage Classes, CRDs ---

async fn k8s_hpas(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let hpas = state.k8s.list_hpas(&namespace).await?;
    Ok(Json(hpas))
}

#[derive(Deserialize)]
struct CreateHpaRequest {
    name: String,
    deployment: String,
    min: i32,
    max: i32,
    cpu_target: i32,
}

async fn k8s_create_hpa(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
    Json(body): Json<CreateHpaRequest>,
) -> Result<impl IntoResponse, ApiError> {
    state
        .k8s
        .create_hpa(
            &namespace,
            &body.name,
            &body.deployment,
            body.min,
            body.max,
            body.cpu_target,
        )
        .await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn k8s_delete_hpa(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_hpa(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_network_policies(
    State(state): State<Arc<AppState>>,
    Path(namespace): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let policies = state.k8s.list_network_policies(&namespace).await?;
    Ok(Json(policies))
}

async fn k8s_delete_network_policy(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    state.k8s.delete_network_policy(&namespace, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn k8s_storage_classes(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let classes = state.k8s.list_storage_classes().await?;
    Ok(Json(classes))
}

async fn k8s_crds(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let crds = state.k8s.list_crds().await?;
    Ok(Json(crds))
}

async fn k8s_helm_list(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let releases = state.k8s.helm_list().await?;
    Ok(Json(releases))
}

#[derive(Deserialize)]
struct HelmUninstallRequest {
    name: String,
    namespace: String,
}

async fn k8s_helm_uninstall(
    State(state): State<Arc<AppState>>,
    Json(body): Json<HelmUninstallRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let result = state.k8s.helm_uninstall(&body.name, &body.namespace).await?;
    Ok(Json(serde_json::json!({ "output": result })))
}

async fn k8s_helm_available(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let available = state.k8s.helm_available().await;
    Ok(Json(serde_json::json!({ "available": available })))
}

// --- Helm Install ---

#[derive(Deserialize)]
struct HelmInstallRequest {
    release_name: String,
    chart: String,
    namespace: String,
    set_values: Option<Vec<String>>,
}

async fn k8s_helm_install(
    State(state): State<Arc<AppState>>,
    Json(body): Json<HelmInstallRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let result = state
        .k8s
        .helm_install(
            &body.release_name,
            &body.chart,
            &body.namespace,
            body.set_values.as_deref(),
        )
        .await?;
    Ok(Json(serde_json::json!({ "output": result })))
}

// --- K8s Pod Terminal WebSocket ---

async fn k8s_pod_terminal_ws(
    State(state): State<Arc<AppState>>,
    Path((namespace, name)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, StatusCode> {
    // Auth via query param. Be strict when `api_token` is empty: a latent
    // regression in `ensure_token` must never allow unauthenticated WS.
    let token = params.get("token").map(|s| s.as_str()).unwrap_or("");
    use subtle::ConstantTimeEq;
    if state.api_token.is_empty()
        || state.api_token.len() != token.len()
        || state.api_token.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() != 1
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    // Validate pod / namespace names so they can't be reinterpreted as
    // kubectl flags (e.g. a name of `--as=system:admin`).
    if orca_backend_common::k8s::validate_k8s_name(&namespace).is_err()
        || orca_backend_common::k8s::validate_k8s_name(&name).is_err()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(ws.on_upgrade(move |socket| handle_k8s_pod_terminal(socket, namespace, name)))
}

async fn handle_k8s_pod_terminal(socket: WebSocket, namespace: String, name: String) {
    use tokio::process::Command as TokioCommand;

    // Spawn kubectl exec process. `.kill_on_drop(true)` ensures the child
    // doesn't outlive the WebSocket handler — without it, a client that
    // disconnects leaves kubectl (and the underlying `exec` session)
    // running until it hits its own EOF on stdin.
    #[cfg(target_os = "windows")]
    let child_result = {
        TokioCommand::new("wsl")
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .args([
                "-d", "orca", "-u", "root", "--exec", "k3s", "kubectl", "exec", "-it", &name, "-n", &namespace, "--",
                "sh",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    };

    #[cfg(not(target_os = "windows"))]
    let child_result = {
        let path = std::env::var("PATH").unwrap_or_default();
        TokioCommand::new("kubectl")
            .env(
                "PATH",
                format!("/usr/local/bin:/opt/homebrew/bin:/opt/homebrew/sbin:{path}"),
            )
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .args(["--context", "orca", "exec", "-it", &name, "-n", &namespace, "--", "sh"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    };

    let mut child = match child_result {
        Ok(c) => c,
        Err(e) => {
            let (mut ws_sender, _) = socket.split();
            let _ = ws_sender
                .send(Message::Text(format!("\r\nFailed to spawn kubectl: {e}\r\n").into()))
                .await;
            return;
        }
    };

    let mut stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            let (mut ws_sender, _) = socket.split();
            let _ = ws_sender
                .send(Message::Text("\r\nFailed to capture stdin\r\n".into()))
                .await;
            return;
        }
    };
    let mut stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            let (mut ws_sender, _) = socket.split();
            let _ = ws_sender
                .send(Message::Text("\r\nFailed to capture stdout\r\n".into()))
                .await;
            return;
        }
    };
    let mut stderr = match child.stderr.take() {
        Some(s) => s,
        None => {
            let (mut ws_sender, _) = socket.split();
            let _ = ws_sender
                .send(Message::Text("\r\nFailed to capture stderr\r\n".into()))
                .await;
            return;
        }
    };

    let (mut ws_sender, mut ws_receiver) = socket.split();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);

    // Stdout -> channel
    let tx_stdout = tx.clone();
    let stdout_task = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if tx_stdout.send(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Stderr -> channel
    let tx_stderr = tx.clone();
    let stderr_task = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if tx_stderr.send(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    // Channel -> WebSocket
    let output_task = tokio::spawn(async move {
        while let Some(data) = rx.recv().await {
            if ws_sender.send(Message::Binary(data.into())).await.is_err() {
                break;
            }
        }
    });

    // WebSocket -> stdin
    let input_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_receiver.next().await {
            match msg {
                Message::Text(text) => {
                    // Ignore resize JSON messages (kubectl exec doesn't support dynamic resize)
                    if text.starts_with('{')
                        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                        && val.get("cols").is_some()
                        && val.get("rows").is_some()
                    {
                        continue;
                    }
                    if stdin.write_all(text.as_bytes()).await.is_err() {
                        break;
                    }
                }
                Message::Binary(data) => {
                    if stdin.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    tokio::select! {
        _ = output_task => {}
        _ = input_task => {}
        _ = stdout_task => {}
        _ = stderr_task => {}
        _ = child.wait() => {}
    }

    // Whichever branch fired the select first, any others might still be
    // alive — explicitly ask the child to exit before it drops. `start_kill`
    // is a no-op if the process has already exited.
    let _ = child.start_kill();
}
