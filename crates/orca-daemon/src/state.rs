use std::sync::Arc;

use tokio::sync::{Mutex, Notify, RwLock, broadcast};

use orca_backend_common::BollardRuntime;
use orca_backend_common::k8s::K3sManager;
use orca_core::config::OrcaConfig;
use orca_core::event::Event;

/// Shared application state for the daemon.
///
/// The runtime is wrapped in RwLock so it can be hot-swapped when
/// reconnecting to Docker without restarting the daemon.
pub struct AppState {
    pub config: Mutex<OrcaConfig>,
    pub runtime: RwLock<Arc<BollardRuntime>>,
    pub k8s: Arc<K3sManager>,
    pub events_tx: broadcast::Sender<Event>,
    /// API authentication token. Empty string means auth is disabled (--no-auth).
    pub api_token: String,
    /// Fired when the runtime is hot-swapped so background tasks can
    /// re-subscribe against the new runtime immediately instead of
    /// polling.
    pub swap_notify: Arc<Notify>,
    /// Set until the daemon's first attempt to reach the engine is over,
    /// which can take minutes while a VM boots.
    pub engine_starting: std::sync::atomic::AtomicBool,
}

impl AppState {
    pub fn new(
        config: OrcaConfig,
        runtime: Arc<BollardRuntime>,
        k8s: Arc<K3sManager>,
        events_tx: broadcast::Sender<Event>,
        api_token: String,
    ) -> Self {
        Self {
            config: Mutex::new(config),
            runtime: RwLock::new(runtime),
            k8s,
            events_tx,
            api_token,
            swap_notify: Arc::new(Notify::new()),
            engine_starting: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// Get the current runtime (read lock — fast, concurrent).
    pub async fn rt(&self) -> Arc<BollardRuntime> {
        self.runtime.read().await.clone()
    }

    /// Swap the runtime with a new connection (write lock — exclusive).
    pub async fn swap_runtime(&self, new_runtime: Arc<BollardRuntime>) {
        let mut guard = self.runtime.write().await;
        *guard = new_runtime;
        drop(guard);
        // Wake any task that was waiting on the old subscription so it can
        // re-subscribe against the new runtime immediately.
        self.swap_notify.notify_waiters();
        tracing::info!("Runtime connection hot-swapped successfully");
    }

    /// State for tests of the HTTP layer: default config (not read from or
    /// written to disk), an engine client for an address that never answers
    /// (so nothing reaches a real Docker), and the given API token.
    #[cfg(test)]
    pub fn for_tests(api_token: &str) -> Arc<Self> {
        let docker = bollard::Docker::connect_with_http("http://127.0.0.1:9", 1, bollard::API_DEFAULT_VERSION)
            .expect("a client for an address that never answers");
        Arc::new(Self::new(
            OrcaConfig::default(),
            Arc::new(BollardRuntime::new(docker)),
            Arc::new(K3sManager::new()),
            broadcast::channel(16).0,
            api_token.to_string(),
        ))
    }
}
