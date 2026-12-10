//! TCP tunnels over WebSocket: to a host, and port-forwards to a Kubernetes service.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Router,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use futures::{SinkExt, StreamExt as FuturesStreamExt};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::state::AppState;

use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // TCP tunnel (WebSocket-based port forwarding for remote hosts)
        .route("/tunnel", get(tunnel_ws))
        .route(
            "/k8s/port-forward/{namespace}/{service}/{port}",
            get(k8s_port_forward_ws),
        )
}

// --- TCP Tunnel (WebSocket-based port forwarding) ---

#[derive(Deserialize)]
struct TunnelParams {
    host: String,
    port: u16,
    token: String,
}

async fn tunnel_ws(
    State(state): State<Arc<AppState>>,
    Query(params): Query<TunnelParams>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, StatusCode> {
    // Auth via query param (WebSocket can't send headers in browser)
    use subtle::ConstantTimeEq;
    let token = &params.token;
    if state.api_token.is_empty()
        || state.api_token.len() != token.len()
        || state.api_token.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() != 1
    {
        return Err(StatusCode::UNAUTHORIZED);
    }

    // Basic validation
    if params.port == 0 {
        return Err(StatusCode::BAD_REQUEST);
    }

    // Block known-dangerous metadata/loopback/private endpoints. `host`
    // may arrive in many equivalent forms — `127.1`, `2130706433`,
    // `0x7f000001`, `0`, `LOCALHOST.`, IPv6 `::1`, or a hostname whose DNS
    // entry resolves to a private address. We guard all of them by
    // resolving `host:port` via `tokio::net::lookup_host` and rejecting if
    // ANY resolved address is loopback/private/metadata. We then connect
    // to the already-resolved `SocketAddr` so a DNS-rebinding attacker
    // can't flip the answer between check and connect.
    let mut h = params.host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || h.len() > 253 {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Reject bare numeric-IP forms that aren't dotted-quad/IPv6 — they
    // exist solely to confuse allowlist checks. If it parses as a u32
    // decimal, or starts with `0x`, or is pure octal, we canonicalize by
    // requiring the user to spell out a real IPv4/IPv6 literal.
    if h.bytes().all(|b| b.is_ascii_digit()) || h.starts_with("0x") || h.starts_with("0X") {
        tracing::warn!("Tunnel: refusing non-canonical numeric host '{h}'");
        return Err(StatusCode::FORBIDDEN);
    }
    // Block well-known synthetic names.
    if h == "localhost" || h == "metadata.google.internal" || h == "metadata" {
        tracing::warn!("Tunnel: refusing to connect to metadata/loopback host '{h}'");
        return Err(StatusCode::FORBIDDEN);
    }

    // Strip brackets from a bracketed-IPv6 form before passing to lookup_host.
    if h.starts_with('[') && h.ends_with(']') {
        h = h[1..h.len() - 1].to_string();
    }

    let lookup_target = format!("{h}:{}", params.port);
    let resolved: Vec<std::net::SocketAddr> = match tokio::net::lookup_host(&lookup_target).await {
        Ok(it) => it.collect(),
        Err(e) => {
            tracing::warn!("Tunnel: DNS lookup failed for '{lookup_target}': {e}");
            return Err(StatusCode::BAD_REQUEST);
        }
    };
    if resolved.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if resolved.iter().any(|sa| is_private_or_loopback(&sa.ip())) {
        tracing::warn!("Tunnel: refusing '{h}' — resolves to a private/loopback/metadata address");
        return Err(StatusCode::FORBIDDEN);
    }

    tracing::info!("Tunnel: opening connection to {}:{}", params.host, params.port);
    // Pass the already-resolved addresses along so handle_tunnel doesn't
    // re-resolve via getaddrinfo (which could return a different answer
    // under DNS rebinding).
    Ok(ws.on_upgrade(move |socket| handle_tunnel(socket, params.host, resolved)))
}

async fn handle_tunnel(socket: WebSocket, host: String, resolved: Vec<std::net::SocketAddr>) {
    // Connect to the FIRST resolved address — we already verified above
    // that none of the addresses are private/loopback/metadata, so pick
    // any. This prevents DNS-rebinding between check and connect.
    let addr = resolved[0];
    let port = addr.port();
    let tcp_stream = match tokio::net::TcpStream::connect(addr).await {
        Ok(s) => {
            tracing::info!("Tunnel: connected to {host}:{port}");
            s
        }
        Err(e) => {
            tracing::warn!("Tunnel: failed to connect to {host}:{port}: {e}");
            let (mut sender, _) = socket.split();
            let _ = sender
                .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                    code: 1011,
                    reason: format!("Cannot connect to {host}:{port}: {e}").into(),
                })))
                .await;
            return;
        }
    };

    let (mut tcp_read, mut tcp_write) = tcp_stream.into_split();
    let (mut ws_sender, mut ws_receiver) = socket.split();

    // TCP → WebSocket
    let tcp_to_ws = tokio::spawn(async move {
        let mut buf = vec![0u8; 32768];
        loop {
            match tcp_read.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if ws_sender.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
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
                Message::Binary(data) => {
                    if tcp_write.write_all(&data).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    });

    tokio::select! {
        _ = tcp_to_ws => {},
        _ = ws_to_tcp => {},
    }
    tracing::info!("Tunnel: closed connection to {host}:{port}");
}

/// GET /k8s/port-forward/{namespace}/{service}/{port}?token=…: one TCP
/// connection to a Kubernetes service, through the API server's
/// port-forward. The desktop app opens one per connection to its local port.
async fn k8s_port_forward_ws(
    State(state): State<Arc<AppState>>,
    Path((namespace, service, port)): Path<(String, String, u16)>,
    Query(params): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, StatusCode> {
    use subtle::ConstantTimeEq;
    let token = params.get("token").map(|s| s.as_str()).unwrap_or("");
    if state.api_token.is_empty()
        || state.api_token.len() != token.len()
        || state.api_token.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() != 1
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let stream = state
        .k8s
        .service_port_stream(&namespace, &service, port)
        .await
        .map_err(|e| {
            tracing::warn!("Port forward to {namespace}/{service}:{port}: {e:#}");
            StatusCode::BAD_GATEWAY
        })?;
    Ok(ws.on_upgrade(move |socket| async move {
        let (mut read, mut write) = tokio::io::split(stream);
        let (mut ws_sender, mut ws_receiver) = socket.split();
        let to_ws = tokio::spawn(async move {
            let mut buf = vec![0u8; 32768];
            loop {
                match read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if ws_sender.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
            let _ = ws_sender.close().await;
        });
        let from_ws = tokio::spawn(async move {
            while let Some(Ok(msg)) = ws_receiver.next().await {
                match msg {
                    Message::Binary(data) => {
                        if write.write_all(&data).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
        tokio::select! {
            _ = to_ws => {},
            _ = from_ws => {},
        }
    }))
}
