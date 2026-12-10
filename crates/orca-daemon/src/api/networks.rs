//! Networks: list, create, remove and the topology view.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get},
};
use orca_core::network::NetworkManager;
use serde::Deserialize;

use crate::state::AppState;

use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Networks
        .route("/networks", get(list_networks).post(create_network_handler))
        .route("/networks/topology", get(network_topology))
        .route("/networks/{name}", get(inspect_network))
        .route("/networks/{name}", delete(remove_network_handler))
}

// --- Networks ---

async fn list_networks(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let networks = NetworkManager::list(state.rt().await.as_ref()).await?;
    Ok(Json(networks))
}

async fn inspect_network(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let network = NetworkManager::inspect(state.rt().await.as_ref(), &name).await?;
    Ok(Json(network))
}

#[derive(Deserialize)]
struct CreateNetworkRequest {
    name: String,
    #[serde(default = "default_bridge_driver")]
    driver: String,
}

fn default_bridge_driver() -> String {
    "bridge".to_string()
}

async fn create_network_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateNetworkRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let network = NetworkManager::create(state.rt().await.as_ref(), &body.name, &body.driver).await?;
    Ok((StatusCode::CREATED, Json(network)))
}

async fn remove_network_handler(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    NetworkManager::remove(state.rt().await.as_ref(), &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn network_topology(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let networks = state
        .rt()
        .await
        .docker
        .list_networks::<String>(None)
        .await
        .map_err(|e| ApiError(anyhow::anyhow!("Failed to list networks: {e}")))?;

    let mut topology = Vec::new();
    for net in &networks {
        let net_name = net.name.clone().unwrap_or_default();
        let net_id = net.id.clone().unwrap_or_default();
        let driver = net.driver.clone().unwrap_or_default();

        let (subnet, gateway) = net
            .ipam
            .as_ref()
            .and_then(|ipam| ipam.config.as_ref())
            .and_then(|configs: &Vec<_>| configs.first())
            .map(|c| (c.subnet.clone(), c.gateway.clone()))
            .unwrap_or((None, None));

        // Inspect the network to get connected containers (list doesn't include them)
        let mut containers = Vec::new();
        if let Ok(detail) = state.rt().await.docker.inspect_network::<String>(&net_id, None).await
            && let Some(ref cmap) = detail.containers
        {
            for (cid, endpoint) in cmap {
                let cname = endpoint
                    .name
                    .clone()
                    .unwrap_or_else(|| cid[..12.min(cid.len())].to_string());
                let ip = endpoint.ipv4_address.clone().unwrap_or_default();
                containers.push(serde_json::json!({
                    "id": cid,
                    "name": cname,
                    "ip": ip,
                }));
            }
        }

        topology.push(serde_json::json!({
            "id": net_id,
            "name": net_name,
            "driver": driver,
            "subnet": subnet,
            "gateway": gateway,
            "containers": containers,
        }));
    }

    Ok(Json(topology))
}
