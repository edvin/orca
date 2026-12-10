//! Webhooks and auto-deploy rules, their history, and scheduled actions.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, post},
};
use serde::Deserialize;

use crate::state::AppState;

use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Webhooks (HMAC-authenticated, no bearer token)
        .route("/webhooks/github", post(webhook_github))
        .route("/webhooks/dockerhub", post(webhook_dockerhub))
        // Auto-deploy rules
        .route("/deploy/rules", get(list_deploy_rules).post(save_deploy_rule))
        .route("/deploy/rules/{id}", delete(delete_deploy_rule))
        .route("/deploy/history", get(list_deploy_history))
        .route("/deploy/test", post(test_deploy_rule))
        .route("/deploy/webhook-secret", post(save_webhook_secret))
        // Scheduled actions
        .route("/schedules", get(list_schedules).post(save_schedule))
        .route("/schedules/{id}", delete(delete_schedule))
}

/// Caps how many auto-deploy background tasks can run at once so a
/// burst of Docker Hub webhooks cannot exhaust the daemon's resources.
static AUTO_DEPLOY_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

// --- Webhooks & Auto-Deploy ---

async fn webhook_github(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, ApiError> {
    // Bound the body size defensively — the outer DefaultBodyLimit should
    // already reject oversize requests, but belt-and-braces.
    if body.len() > orca_core::webhook::MAX_WEBHOOK_BODY_BYTES {
        return Err(anyhow::anyhow!("webhook body too large").into());
    }

    let config = state.config.lock().await.clone();

    let sig_header = headers.get("x-hub-signature-256").and_then(|v| v.to_str().ok());
    let Some(allowed) = webhook_authorized_rules(&config, |secret| {
        orca_core::webhook::require_valid_signature(&[secret], &body, sig_header).is_ok()
    }) else {
        tracing::warn!("GitHub webhook rejected: no configured secret signed it");
        return Err(anyhow::anyhow!("webhook rejected: invalid or missing signature").into());
    };

    let event_type = headers
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    if event_type != "package" && event_type != "registry_package" {
        // Not a package event — acknowledge but skip
        return Ok(Json(
            serde_json::json!({ "accepted": true, "skipped": true, "reason": format!("event type '{event_type}' not handled") }),
        ));
    }

    let payload = orca_core::webhook::parse_github_package_event(&body)
        .map_err(|e| anyhow::anyhow!("Failed to parse webhook: {e}"))?;

    if payload.action != "published" && payload.action != "updated" {
        return Ok(Json(
            serde_json::json!({ "accepted": true, "skipped": true, "reason": format!("action '{}' not handled", payload.action) }),
        ));
    }

    let rules = allowed.filter(config.find_matching_rules(&payload.image, &payload.tag));
    let matched = rules.len();

    if matched > 0 {
        tracing::info!(
            "Webhook: {} rule(s) matched for {}:{}",
            matched,
            payload.image,
            payload.tag
        );
        let image_ref = format!("{}:{}", payload.image, payload.tag);
        let rules: Vec<orca_core::config::DeployRule> = rules.into_iter().cloned().collect();
        let state = state.clone();
        tokio::spawn(async move {
            execute_auto_deploy(&state, &image_ref, &rules).await;
        });
    } else {
        tracing::info!("Webhook: no matching rules for {}:{}", payload.image, payload.tag);
    }

    Ok(Json(serde_json::json!({ "accepted": true, "matched_rules": matched })))
}

async fn webhook_dockerhub(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, ApiError> {
    // Bound request size.
    if body.len() > orca_core::webhook::MAX_WEBHOOK_BODY_BYTES {
        return Err(anyhow::anyhow!("webhook body too large").into());
    }

    let config = state.config.lock().await.clone();

    // Docker Hub webhooks carry no signature, so the secret comes as a
    // shared token: the `X-Orca-Webhook-Token` header, or `?token=` in the
    // webhook URL, which is all Docker Hub can send.
    let provided = headers
        .get("x-orca-webhook-token")
        .and_then(|v| v.to_str().ok())
        .or(query.get("token").map(String::as_str));
    let Some(allowed) = webhook_authorized_rules(&config, |secret| {
        orca_core::webhook::validate_dockerhub_token(secret, provided)
    }) else {
        tracing::warn!("Docker Hub webhook rejected: missing or invalid token");
        return Err(anyhow::anyhow!("unauthorized webhook").into());
    };

    let payload = orca_core::webhook::parse_dockerhub_event(&body)
        .map_err(|e| anyhow::anyhow!("Failed to parse Docker Hub webhook: {e}"))?;

    let rules = allowed.filter(config.find_matching_rules(&payload.image, &payload.tag));
    let matched = rules.len();

    if matched > 0 {
        tracing::info!(
            "Docker Hub webhook: {} rule(s) matched for {}:{}",
            matched,
            payload.image,
            payload.tag
        );
        let image_ref = format!("{}:{}", payload.image, payload.tag);
        let rules: Vec<orca_core::config::DeployRule> = rules.into_iter().cloned().collect();
        let state = state.clone();
        tokio::spawn(async move {
            execute_auto_deploy(&state, &image_ref, &rules).await;
        });
    }

    Ok(Json(serde_json::json!({ "accepted": true, "matched_rules": matched })))
}

/// Which deploy rules a webhook may fire, by the secret it proved: the
/// global secret allows every rule, a rule's own secret only that rule.
enum AllowedRules {
    All,
    Only(Vec<String>),
}

impl AllowedRules {
    fn filter<'a>(&self, rules: Vec<&'a orca_core::config::DeployRule>) -> Vec<&'a orca_core::config::DeployRule> {
        match self {
            AllowedRules::All => rules,
            AllowedRules::Only(ids) => rules.into_iter().filter(|r| ids.contains(&r.id)).collect(),
        }
    }
}

/// `None` when no configured secret is proven (or none is configured), so
/// an unconfigured daemon never accepts a webhook.
fn webhook_authorized_rules(
    config: &orca_core::config::OrcaConfig,
    proves: impl Fn(&str) -> bool,
) -> Option<AllowedRules> {
    if config
        .webhook_secret
        .as_deref()
        .is_some_and(|s| !s.is_empty() && proves(s))
    {
        return Some(AllowedRules::All);
    }
    let ids: Vec<String> = config
        .deploy_rules
        .iter()
        .filter(|r| r.webhook_secret.as_deref().is_some_and(|s| !s.is_empty() && proves(s)))
        .map(|r| r.id.clone())
        .collect();
    (!ids.is_empty()).then_some(AllowedRules::Only(ids))
}

/// Execute auto-deploy for matched rules: pull image, stop old container, start new one.
async fn execute_auto_deploy(state: &Arc<AppState>, image_ref: &str, rules: &[orca_core::config::DeployRule]) {
    use bollard::container::ListContainersOptions;
    use orca_core::config::{DeployRecord, DeployStatus};

    // Cap concurrent auto-deploys so a burst of Docker Hub webhooks cannot
    // fork unbounded background tasks against the container runtime.
    let _permit = match AUTO_DEPLOY_SEM.acquire().await {
        Ok(p) => p,
        Err(_) => {
            tracing::error!("Auto-deploy: semaphore closed");
            return;
        }
    };

    // Pull the new image
    tracing::info!("Auto-deploy: pulling {image_ref}...");
    // A private image needs the registry login saved in Settings → Registries.
    let credentials = state.config.lock().await.find_credentials(image_ref).and_then(|c| {
        Some(bollard::auth::DockerCredentials {
            username: Some(c.username.clone()),
            password: Some(c.password().ok()?),
            serveraddress: Some(c.server.clone()),
            ..Default::default()
        })
    });
    if let Err(e) = pull_image_blocking(&state.rt().await.docker, image_ref, credentials).await {
        tracing::error!("Auto-deploy: failed to pull {image_ref}: {e}");
        // Record failure for all rules
        {
            let mut config = state.config.lock().await;
            for rule in rules {
                config.add_deploy_record(DeployRecord {
                    id: format!(
                        "{:x}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis()
                    ),
                    rule_name: rule.name.clone(),
                    image: image_ref.to_string(),
                    tag: image_ref.split(':').nth(1).unwrap_or("latest").to_string(),
                    container_name: "N/A".to_string(),
                    status: DeployStatus::Failed,
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| format!("{}", d.as_secs()))
                        .unwrap_or_default(),
                    error: Some(format!("Pull failed: {e}")),
                });
            }
            if let Err(save_err) = config.save() {
                tracing::error!(
                    "Auto-deploy: failed to persist pull-failure deploy record for {image_ref}: {save_err}"
                );
            }
        }
        return;
    }
    tracing::info!("Auto-deploy: pulled {image_ref}");

    // Find and redeploy matching containers
    let containers = state
        .rt()
        .await
        .docker
        .list_containers(Some(ListContainersOptions::<String> {
            all: true,
            ..Default::default()
        }))
        .await
        .unwrap_or_default();

    for rule in rules {
        let target_containers: Vec<_> = containers
            .iter()
            .filter(|c| {
                let c_image = c.image.as_deref().unwrap_or("");
                let c_name = c
                    .names
                    .as_ref()
                    .and_then(|names| names.first())
                    .map(|n| n.trim_start_matches('/'))
                    .unwrap_or("");

                // Match by container name if specified, otherwise by image
                if !rule.container_names.is_empty() {
                    rule.container_names.iter().any(|n| n == c_name)
                } else {
                    c_image.contains(&rule.image_pattern)
                }
            })
            .collect();

        for container in target_containers {
            let c_id = container.id.as_deref().unwrap_or("");
            let c_name = container
                .names
                .as_ref()
                .and_then(|names| names.first())
                .map(|n| n.trim_start_matches('/').to_string())
                .unwrap_or_else(|| c_id[..12].to_string());

            tracing::info!("Auto-deploy: redeploying container '{c_name}' with {image_ref}");

            match crate::redeploy::redeploy_container(state, c_id, image_ref).await {
                Ok(new_id) => {
                    tracing::info!(
                        "Auto-deploy: container '{c_name}' redeployed as {}",
                        new_id.get(..12).unwrap_or(&new_id)
                    );
                    let mut config = state.config.lock().await;
                    config.add_deploy_record(DeployRecord {
                        id: format!(
                            "{:x}",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis()
                        ),
                        rule_name: rule.name.clone(),
                        image: image_ref.to_string(),
                        tag: image_ref.split(':').nth(1).unwrap_or("latest").to_string(),
                        container_name: c_name.clone(),
                        status: DeployStatus::Success,
                        timestamp: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| format!("{}", d.as_secs()))
                            .unwrap_or_default(),
                        error: None,
                    });
                    if let Err(save_err) = config.save() {
                        tracing::error!(
                            "Auto-deploy: failed to persist success record for '{c_name}' ({image_ref}): {save_err}"
                        );
                    }
                }
                Err(e) => {
                    tracing::error!("Auto-deploy: failed to redeploy '{c_name}': {e:#}");
                    let mut config = state.config.lock().await;
                    config.add_deploy_record(DeployRecord {
                        id: format!(
                            "{:x}",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis()
                        ),
                        rule_name: rule.name.clone(),
                        image: image_ref.to_string(),
                        tag: image_ref.split(':').nth(1).unwrap_or("latest").to_string(),
                        container_name: c_name.clone(),
                        status: DeployStatus::Failed,
                        timestamp: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| format!("{}", d.as_secs()))
                            .unwrap_or_default(),
                        error: Some(format!("{e:#}")),
                    });
                    if let Err(save_err) = config.save() {
                        tracing::error!(
                            "Auto-deploy: failed to persist failure record for '{c_name}' ({image_ref}): {save_err}"
                        );
                    }
                }
            }
        }
    }
}

/// Pull an image and wait for completion.
async fn pull_image_blocking(
    docker: &bollard::Docker,
    image_ref: &str,
    credentials: Option<bollard::auth::DockerCredentials>,
) -> anyhow::Result<()> {
    use bollard::image::CreateImageOptions;

    let options = CreateImageOptions {
        from_image: image_ref,
        ..Default::default()
    };
    let stream = docker.create_image(Some(options), None, credentials);
    let items: Vec<_> = tokio_stream::StreamExt::collect(stream).await;
    for item in items {
        item.map_err(|e| anyhow::anyhow!("Pull error: {e}"))?;
    }
    Ok(())
}

// --- Deploy Rules CRUD ---

#[derive(Deserialize)]
struct SaveDeployRuleRequest {
    id: Option<String>,
    name: String,
    image_pattern: String,
    #[serde(default)]
    tag_filter: String,
    #[serde(default)]
    container_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    webhook_secret: Option<String>,
    #[serde(default = "default_true_value")]
    enabled: bool,
}

fn default_true_value() -> bool {
    true
}

async fn list_deploy_rules(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    // Don't expose webhook secrets to the frontend
    let rules: Vec<serde_json::Value> = config
        .deploy_rules
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "name": r.name,
                "image_pattern": r.image_pattern,
                "tag_filter": r.tag_filter,
                "container_names": r.container_names,
                "has_secret": r.webhook_secret.is_some(),
                "enabled": r.enabled,
            })
        })
        .collect();
    Ok(Json(rules))
}

async fn save_deploy_rule(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SaveDeployRuleRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    let id = body.id.unwrap_or_else(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        format!("{:x}{:04x}", now.as_millis(), now.subsec_nanos() & 0xFFFF)
    });

    // Update existing or add new
    if let Some(existing) = config.deploy_rules.iter_mut().find(|r| r.id == id) {
        existing.name = body.name;
        existing.image_pattern = body.image_pattern;
        existing.tag_filter = body.tag_filter;
        existing.container_names = body.container_names;
        if body.webhook_secret.is_some() {
            existing.webhook_secret = body.webhook_secret;
        }
        existing.enabled = body.enabled;
    } else {
        config.deploy_rules.push(orca_core::config::DeployRule {
            id: id.clone(),
            name: body.name,
            image_pattern: body.image_pattern,
            tag_filter: body.tag_filter,
            container_names: body.container_names,
            webhook_secret: body.webhook_secret,
            enabled: body.enabled,
        });
    }

    config
        .save()
        .map_err(|e| ApiError(anyhow::anyhow!("Failed to save config: {e}")))?;
    Ok(Json(serde_json::json!({ "id": id })))
}

async fn delete_deploy_rule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    config.deploy_rules.retain(|r| r.id != id);
    config
        .save()
        .map_err(|e| ApiError(anyhow::anyhow!("Failed to save config: {e}")))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_deploy_history(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    Ok(Json(config.deploy_history.clone()))
}

#[derive(Deserialize)]
struct TestDeployRequest {
    image: String,
    tag: String,
}

/// Simulate a webhook — find matching rules and return what would be deployed (dry run).
async fn test_deploy_rule(
    State(state): State<Arc<AppState>>,
    Json(body): Json<TestDeployRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    let rules = config.find_matching_rules(&body.image, &body.tag);
    let matches: Vec<serde_json::Value> = rules
        .iter()
        .map(|r| {
            serde_json::json!({
                "rule_name": r.name,
                "image_pattern": r.image_pattern,
                "tag_filter": r.tag_filter,
                "container_names": r.container_names,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "image": body.image,
        "tag": body.tag,
        "matched_rules": matches,
        "would_deploy": !matches.is_empty(),
    })))
}

#[derive(Deserialize)]
struct WebhookSecretRequest {
    secret: Option<String>,
}

async fn save_webhook_secret(
    State(state): State<Arc<AppState>>,
    Json(body): Json<WebhookSecretRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    config.webhook_secret = body.secret;
    config
        .save()
        .map_err(|e| ApiError(anyhow::anyhow!("Failed to save config: {e}")))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

// --- Scheduled Actions ---

async fn list_schedules(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let config = state.config.lock().await;
    Ok(Json(serde_json::to_value(&config.schedules).unwrap_or_default()))
}

#[derive(Deserialize)]
struct SaveScheduleRequest {
    id: Option<String>,
    name: String,
    container: String,
    action: orca_core::config::ScheduledActionKind,
    cron: String,
    #[serde(default = "default_true_value")]
    enabled: bool,
    #[serde(default)]
    build_target: Option<String>,
}

async fn save_schedule(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SaveScheduleRequest>,
) -> Result<impl IntoResponse, ApiError> {
    // Validate cron expression
    crate::cron_expr::parse(&body.cron).map_err(|e| ApiError::bad_request(format!("Invalid schedule: {e}")))?;

    let mut config = state.config.lock().await;
    let id = body.id.unwrap_or_else(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        format!("{:x}{:04x}", now.as_millis(), now.subsec_nanos() & 0xFFFF)
    });

    if let Some(existing) = config.schedules.iter_mut().find(|s| s.id == id) {
        existing.name = body.name;
        existing.container = body.container;
        existing.action = body.action;
        existing.cron = body.cron;
        existing.enabled = body.enabled;
        existing.build_target = body.build_target;
    } else {
        config.schedules.push(orca_core::config::ScheduledAction {
            id: id.clone(),
            name: body.name,
            container: body.container,
            action: body.action,
            cron: body.cron,
            enabled: body.enabled,
            last_run: None,
            build_target: body.build_target,
        });
    }

    config
        .save()
        .map_err(|e| ApiError(anyhow::anyhow!("Failed to save config: {e}")))?;
    Ok(Json(serde_json::json!({ "id": id })))
}

async fn delete_schedule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let mut config = state.config.lock().await;
    config.schedules.retain(|s| s.id != id);
    config
        .save()
        .map_err(|e| ApiError(anyhow::anyhow!("Failed to save config: {e}")))?;
    Ok(StatusCode::NO_CONTENT)
}
