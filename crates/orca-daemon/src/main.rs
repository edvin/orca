use std::net::SocketAddr;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use tokio::sync::broadcast;
use tracing_subscriber::EnvFilter;

mod agent;
mod api;
mod build_manager;
mod config_api;
mod cron_expr;
mod databases;
mod desktop;
mod dev;
mod diagnostics;
mod docs;
mod engine;
#[cfg(any(windows, test))]
mod engine_proxy;
mod folders;
mod gateway;
mod gateway_sync;
#[cfg(any(windows, test))]
mod host_relay;
mod landing;
mod lima;
mod local_ai;
mod port_probe;
mod project_config;
mod redeploy;
mod requests;
mod secrets;
mod stack_files;
mod stack_profiles;
mod stack_yaml;
mod state;
mod update;
mod workspace;
mod workspace_check;
mod workspace_review;

use state::AppState;

/// mimalloc for the static musl build only.
///
/// musl's allocator is much slower than glibc's once several threads allocate at
/// the same time, and this is a multi-threaded tokio server — every request,
/// stream and scheduler tick goes through it. The glibc and macOS builds keep
/// their platform allocator, which does not have the problem; switching them too
/// would be a change with no measured reason behind it.
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "orca-daemon", about = "Orca container management daemon")]
struct Args {
    /// Listen on a Unix socket instead of TCP.
    /// Pass "auto" to use the default path ($XDG_RUNTIME_DIR/orca-daemon.sock).
    #[arg(long, value_name = "PATH")]
    socket: Option<String>,

    /// TCP port to listen on (default: 9477, ignored if --socket is set).
    #[arg(long, default_value = "9477")]
    port: u16,

    /// Bind address for TCP mode.
    #[arg(long, default_value = "127.0.0.1")]
    bind: String,
}

#[cfg(unix)]
fn default_socket_path() -> PathBuf {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/tmp"));
    runtime_dir.join("orca-daemon.sock")
}

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    find_homebrew_tools();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let result = rt.block_on(run());
    // Background tasks end here; a blocking one (a `docker` call, a file
    // walk) gets a moment, not a say in when the daemon exits.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}

/// An app opened from the Dock, or at login, gets launchd's PATH
/// (`/usr/bin:/bin:/usr/sbin:/sbin`), which lacks Homebrew's `docker`,
/// `limactl` and `kubectl`: every `docker compose` the daemon runs then fails
/// with "No such file or directory". Started from a terminal it inherits the
/// shell's PATH, and the folders are already there.
#[cfg(target_os = "macos")]
fn find_homebrew_tools() {
    let current = std::env::var("PATH").unwrap_or_default();
    let mut dirs: Vec<&str> = current.split(':').filter(|d| !d.is_empty()).collect();
    for extra in [
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
    ] {
        if !dirs.contains(&extra) && std::path::Path::new(extra).is_dir() {
            dirs.push(extra);
        }
    }
    // SAFETY: called first thing in main, before the runtime or any other
    // thread exists, so nothing reads the environment concurrently.
    unsafe { std::env::set_var("PATH", dirs.join(":")) };
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_ansi(false) // No ANSI colors — output goes to a log file
        .with_env_filter(
            EnvFilter::from_default_env()
                .add_directive("orca_daemon=debug".parse()?)
                .add_directive("orca_backend_common=debug".parse()?)
                .add_directive("orca_core=debug".parse()?),
        )
        .init();

    // Install the rustls `ring` crypto provider process-wide. rustls 0.23
    // does not pick a default provider on its own — every TLS connection
    // would otherwise panic the worker thread with
    //   "Could not automatically determine the process-level CryptoProvider"
    // the first time it tries to handshake (e.g. when the kube client
    // connects to the K8s API server). `install_default` is idempotent
    // when called from one place at startup, and returns Err if something
    // else already installed a provider — which we tolerate.
    // rustls 0.23.42+ deprecates the ring provider because it lacks
    // post-quantum key exchange; moving to aws-lc-rs is its own change.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let args = Args::parse();
    let mut config = orca_core::config::OrcaConfig::load()?;

    // Generate or load API token (mandatory)
    let token = config.ensure_token()?.to_string();
    let config_path = orca_core::config::OrcaConfig::config_path();
    tracing::info!("API token stored in {}", config_path.display());
    let api_token = token;

    // Warn if binding to a non-loopback address
    if !bind_addr(&args.bind, args.port).is_ok_and(|a| a.ip().is_loopback()) {
        tracing::warn!(
            "WARNING: Daemon binding to {} — the API will be network-accessible!",
            args.bind
        );
    }

    // The API starts before the engine is reached: a VM that's slow to boot
    // (or stuck, and restarted by `engine::connect`) can take minutes, and
    // the app must be able to say so. Until then the runtime is one that
    // fails on use, and System Health says the engine is starting. The
    // daemon must also start without Docker/Podman at all, so the GUI can
    // show the Environment page and help the user install prerequisites.
    let runtime = unconnected_runtime();

    // Start the Docker event listener. The inner broadcast::Receiver is
    // bound to whichever BollardRuntime we subscribed to. When
    // `reconnect_runtime` hot-swaps the runtime via `swap_runtime`, the
    // old inner channel closes — we must re-subscribe against the *new*
    // runtime to keep events flowing. The outer `loop` does exactly that.
    let (events_tx, _) = broadcast::channel(256);
    let k8s = Arc::new(orca_backend_common::k8s::K3sManager::from_env());
    let state = Arc::new(AppState::new(config, runtime, k8s, events_tx.clone(), api_token));

    {
        let state_for_events = state.clone();
        let events_tx_clone = events_tx.clone();
        tokio::spawn(async move {
            loop {
                let mut events_rx = state_for_events.rt().await.subscribe_events();
                // Wait for either an event on the current subscription or a
                // hot-swap notification. `Notify::notified` must be created
                // *before* we start waiting so we don't miss a swap that
                // happens between subscribe and the first `.notified().await`.
                let swap_notify = state_for_events.swap_notify.clone();
                loop {
                    let notified = swap_notify.notified();
                    tokio::select! {
                        event = events_rx.recv() => match event {
                            Ok(event) => { let _ = events_tx_clone.send(event); }
                            // Some events were dropped; the stream itself is fine.
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        },
                        _ = notified => break,
                    }
                }
                // Either the inner receiver closed or a swap was signalled.
                // Loop back and re-subscribe against the (possibly new)
                // runtime. No polling sleep needed.
            }
        });
    }

    // Reach the engine, then start what works with it.
    {
        let state = state.clone();
        tokio::spawn(async move {
            if let Some(rt) = connect_runtime(&state).await {
                state.swap_runtime(rt).await;
            }
            state.engine_starting.store(false, std::sync::atomic::Ordering::Relaxed);

            // Windows: keep Orca's WSL distro running (WSL stops a distro soon after
            // its last process exits) and let the engine reach folders in distros
            // started since.
            #[cfg(windows)]
            {
                // docker.exe's way into Orca's engine (its `orca` context).
                tokio::spawn(engine_proxy::serve_pipe());
                // The distro whose `docker` uses Orca's engine, for its /home.
                orca_backend_common::wsl::set_integrated(state.config.lock().await.wsl_integration.distro.clone());
                // Dev servers on Windows' localhost, for containers.
                tokio::spawn(host_relay::run(state.clone()));
                let state = state.clone();
                tokio::spawn(async move {
                    use orca_backend_common::wsl;
                    loop {
                        if state.rt().await.host.as_deref() == Some(wsl::address().as_str()) {
                            wsl::keep_running().await;
                            wsl::share_distros().await;
                            // WSL's NAT address changes when WSL restarts.
                            gateway::set_windows_host_ip(wsl::windows_ip().await);
                        } else if wsl::exists().await {
                            // Not connected at startup (a cold WSL takes a while):
                            // keep trying here, with the API already up.
                            if let Some(docker) = wsl::connect(90).await {
                                gateway::set_windows_host_ip(wsl::windows_ip().await);
                                state.swap_runtime(engine::Endpoint::OrcaWsl.runtime(docker)).await;
                                tracing::info!("Connected to Orca's engine (WSL distro {})", wsl::DISTRO);
                                continue;
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    }
                });
            }

            // The scheduled actions runner (checks every 60 seconds).
            let scheduler_state = state.clone();
            dev::activity::spawn(state.clone());
            gateway_sync::spawn(state.clone());
            gateway::resync_on_start(state.clone());
            // Ask the user's shell for its PATH now, not when a setup
            // command first needs it.
            std::thread::spawn(|| {
                dev::ops::user_shell_path();
            });
            workspace::spawn(state.clone());
            tokio::spawn(async move {
                run_scheduler(scheduler_state).await;
            });
        });
    }

    let app = api::app(state.clone());

    #[cfg(unix)]
    if let Some(socket_arg) = args.socket {
        // Unix socket mode (Linux/macOS only)
        let socket_path = if socket_arg == "auto" {
            default_socket_path()
        } else {
            PathBuf::from(socket_arg)
        };

        if socket_path.exists() {
            std::fs::remove_file(&socket_path)?;
        }

        tracing::info!("Orca daemon listening on unix:{}", socket_path.display());

        let listener = tokio::net::UnixListener::bind(&socket_path)?;

        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o660))?;
        }

        serve_until_shutdown(axum::serve(listener, app).with_graceful_shutdown(shutdown_signal())).await?;
        finish(&state).await;

        let _ = std::fs::remove_file(&socket_path);
        return Ok(());
    }

    // TCP mode (default, works on all platforms)
    let addr = bind_addr(&args.bind, args.port)?;
    tracing::info!("Orca daemon listening on {addr}");
    let listener = match listen(addr) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            // Check if another daemon is already running
            let client = reqwest::Client::new();
            if let Ok(resp) = client
                .get(format!("http://{addr}/api/v1/health"))
                .timeout(std::time::Duration::from_secs(2))
                .send()
                .await
                && resp.status().is_success()
            {
                tracing::info!("Another Orca daemon is already running on {addr}");
                return Ok(());
            }
            anyhow::bail!(
                "Port {addr} is already in use by another process. \
                 Try a different port with --port or stop the other process."
            );
        }
        Err(e) => return Err(e.into()),
    };
    serve_until_shutdown(axum::serve(listener, app).with_graceful_shutdown(shutdown_signal())).await?;
    finish(&state).await;

    Ok(())
}

/// How long requests underway get to finish once a shutdown begins. Event
/// streams and terminals never end by themselves, so they're cut off then.
const DRAIN: std::time::Duration = std::time::Duration::from_secs(3);

/// Resolves on SIGTERM, Ctrl-C or `POST /system/shutdown`.
async fn shutdown_signal() {
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => tracing::info!("Ctrl-C: shutting down"),
        _ = term => tracing::info!("SIGTERM: shutting down"),
        _ = api::SHUTDOWN.notified() => {}
    }
    DRAIN_STARTED.notify_one();
}

static DRAIN_STARTED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Serve until a shutdown, then give requests underway [`DRAIN`] to finish.
async fn serve_until_shutdown<F>(serve: F) -> std::io::Result<()>
where
    F: std::future::IntoFuture<Output = std::io::Result<()>>,
{
    let serve = serve.into_future();
    tokio::pin!(serve);
    tokio::select! {
        r = &mut serve => return r,
        _ = DRAIN_STARTED.notified() => {}
    }
    if tokio::time::timeout(DRAIN, &mut serve).await.is_err() {
        tracing::info!(
            "Connections still open after {}s (event streams, terminals); closing them",
            DRAIN.as_secs()
        );
    }
    Ok(())
}

/// After the server stopped: save the config, so nothing changed in memory
/// is lost, and leave background tasks to end with the runtime.
async fn finish(state: &AppState) {
    if let Err(e) = state.config.lock().await.save() {
        tracing::warn!("Couldn't save the config on shutdown: {e}");
    }
    tracing::info!("Orca daemon stopped");
}

/// Connect to the engine Orca uses (see `engine::connect`), never Docker
/// Desktop's; a choice made on this start is saved. Without one, a client
/// that fails on use: System Health guides the setup.
async fn connect_runtime(state: &AppState) -> Option<Arc<orca_backend_common::BollardRuntime>> {
    tracing::info!("Searching for container runtime...");
    let before = state.config.lock().await.engine.clone();
    let mut choice = before.clone();
    let mut log = Vec::new();
    let connected = engine::connect(&mut choice, &mut log).await;
    for line in &log {
        tracing::info!("Engine: {line}");
    }
    if choice != before {
        let mut config = state.config.lock().await;
        config.engine = choice;
        if let Err(e) = config.save() {
            tracing::warn!("Could not save the engine choice: {e}");
        }
    }
    if let Some((rt, method)) = connected {
        let kind = rt.detect_runtime().await;
        tracing::info!("Connected to {kind:?} runtime via {method}");
        return Some(rt);
    }

    tracing::warn!("No container runtime available");
    tracing::warn!("Daemon will start without runtime — Environment page will guide setup");
    None
}

/// A client that fails on use, until the engine is reached. Not the
/// platform defaults: those reach Docker Desktop's socket or pipe, which
/// Orca never uses.
fn unconnected_runtime() -> Arc<orca_backend_common::BollardRuntime> {
    Arc::new(orca_backend_common::BollardRuntime::new(
        bollard::Docker::connect_with_http("http://127.0.0.1:9", 5, bollard::API_DEFAULT_VERSION)
            .expect("a client for an address that never answers"),
    ))
}

/// Common PATH extension for invoking Lima — Homebrew prefixes are not on
/// the default `launchd` PATH that Tauri inherits.
#[cfg(target_os = "macos")]
fn lima_path_env() -> String {
    format!(
        "/opt/homebrew/bin:/usr/local/bin:{}",
        std::env::var("PATH").unwrap_or_default()
    )
}

/// Find Orca's Lima VM and the status `limactl list` reports for it.
/// Returns (name, status) where status is one of "Running", "Stopped", "Broken",
/// or another Lima-defined string. Prefers "orca", then "docker" as fallback.
#[cfg(target_os = "macos")]
async fn find_lima_vm() -> Option<(&'static str, String)> {
    use tokio::process::Command;
    let out = Command::new("limactl")
        .env("PATH", lima_path_env())
        .args(["list", "--format", "{{.Name}}\t{{.Status}}"])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut orca = None;
    let mut docker = None;
    for line in text.lines() {
        let mut it = line.split('\t');
        let name = it.next().unwrap_or("").trim();
        let status = it.next().unwrap_or("").trim().to_string();
        match name {
            "orca" => orca = Some(("orca", status)),
            "docker" => docker = Some(("docker", status)),
            _ => {}
        }
    }
    orca.or(docker)
}

/// Attempt to start the Lima VM. Captures stderr and returns it on failure
/// so callers can log the actual reason (stale pid file, disk lock,
/// "Broken" state, etc.) instead of a silent timeout.
#[cfg(target_os = "macos")]
async fn lima_start(name: &str) -> Result<(), String> {
    use tokio::process::Command;
    if orca_core::vm_boot::rescue_running() {
        return Err("System Health is rescuing the VM".into());
    }
    // A boot takes under a minute; Lima's own default waits ten. A VM that
    // stops at a prompt early in boot would keep the engine "starting" for
    // half an hour across the recovery tiers below.
    let out = Command::new("limactl")
        .env("PATH", lima_path_env())
        .args(["start", "--timeout", "5m", name])
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("spawn failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Err(if stderr.is_empty() { stdout } else { stderr })
    }
}

/// Force-stop the Lima VM and remove leftover unix sockets so a subsequent
/// `limactl start` can recover from a half-dead state. Lima itself usually
/// clears stale PID files, but the forwarded docker.sock and ha.sock files
/// are unix sockets created by the host agent — if the agent was killed by
/// a host reboot, they can persist with no listener and confuse Bollard.
#[cfg(target_os = "macos")]
async fn lima_force_recover(name: &str) {
    use tokio::process::Command;
    if orca_core::vm_boot::rescue_running() {
        tracing::info!("Lima VM '{name}': System Health is rescuing it; not stopping it");
        return;
    }
    tracing::warn!("Lima VM '{name}': attempting force-stop recovery");
    let stop = Command::new("limactl")
        .env("PATH", lima_path_env())
        .args(["stop", "--force", name])
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(60), stop)
        .await
        .unwrap_or_else(|_| Err(std::io::Error::other("timed out after 60s")))
    {
        Ok(o) if o.status.success() => tracing::info!("Lima VM '{name}': force-stop succeeded"),
        Ok(o) => tracing::warn!(
            "Lima VM '{name}': force-stop returned {}: {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => tracing::warn!("Lima VM '{name}': force-stop failed: {e}"),
    }

    remove_stale_lima_sockets(name);
}

/// Remove leftover host-agent unix sockets (`sock/docker.sock`, `ha.sock`) for
/// a Lima VM. After a warm VM restart — or any time the host agent was killed —
/// these can persist with no listener and confuse Bollard or the next
/// `limactl start`. Files that hold VM identity or user data (`lima.yaml`,
/// `diffdisk`, `cidata.iso`, PID files) are NOT touched. Used both by the
/// tier-2 force-recover and on any Orca-initiated restart so a warm restart
/// gets the same clean-socket treatment a host reboot does for free.
#[cfg(target_os = "macos")]
fn remove_stale_lima_sockets(name: &str) {
    let home = std::env::var("HOME").unwrap_or_default();
    for stale in &[
        format!("{home}/.lima/{name}/sock/docker.sock"),
        format!("{home}/.lima/{name}/ha.sock"),
    ] {
        if std::path::Path::new(stale).exists() {
            match std::fs::remove_file(stale) {
                Ok(_) => tracing::info!("Removed stale socket: {stale}"),
                Err(e) => tracing::debug!("Could not remove {stale}: {e}"),
            }
        }
    }
}

/// Deep clean: remove every ephemeral state file Lima writes during boot
/// (PID files, all sockets under `sock/`, log files). Preserves
/// `lima.yaml`, `diffdisk`, `basedisk`, `cidata.iso`, ssh keys — anything
/// that holds user data or VM identity. Used when tier-2 force-recover
/// wasn't enough.
#[cfg(target_os = "macos")]
fn lima_deep_clean(name: &str) {
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = format!("{home}/.lima/{name}");

    // Remove the entire forwarded-socket directory — Lima recreates it on
    // start. Anything in there is host-managed runtime state.
    let sock_dir = format!("{dir}/sock");
    if std::path::Path::new(&sock_dir).exists() {
        match std::fs::remove_dir_all(&sock_dir) {
            Ok(_) => tracing::info!("Lima VM '{name}': removed stale sock/ directory"),
            Err(e) => tracing::debug!("Could not remove {sock_dir}: {e}"),
        }
    }

    // Individual ephemeral files. These are all re-created by lima on
    // boot — none of them hold user data. We deliberately do NOT touch
    // `lima.yaml`, `*disk*`, `cidata.iso`, or anything under `_config/`.
    let ephemerals = [
        "ha.pid",
        "qemu.pid",
        "ha.sock",
        "ha.stdout.log",
        "ha.stderr.log",
        "serial0.log",
        "serial0.sock",
        "serialv.log",
        "serialv.sock",
        "serialp.log",
        "serialp.sock",
        "vz-identifier",
    ];
    for name in &ephemerals {
        let p = format!("{dir}/{name}");
        if std::path::Path::new(&p).exists() {
            match std::fs::remove_file(&p) {
                Ok(_) => tracing::info!("Lima VM '{}': removed stale {name}", name),
                Err(e) => tracing::debug!("Could not remove {p}: {e}"),
            }
        }
    }
}

/// Poll for the Lima Docker socket and return a Bollard client once a
/// real `ping` succeeds. File existence alone is not enough — after a
/// host reboot the socket inode often lingers without a listener.
#[cfg(target_os = "macos")]
async fn wait_for_lima_docker(name: &str, attempts: u32) -> Option<bollard::Docker> {
    let home = std::env::var("HOME").unwrap_or_default();
    let socket = format!("{home}/.lima/{name}/sock/docker.sock");
    for attempt in 1..=attempts {
        if std::path::Path::new(&socket).exists()
            && let Ok(docker) = bollard::Docker::connect_with_socket(&socket, 120, bollard::API_DEFAULT_VERSION)
            && docker.ping().await.is_ok()
        {
            tracing::info!("Connected to Docker via Lima VM '{name}' (attempt {attempt}/{attempts})");
            return Some(docker);
        }
        if attempt < attempts {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }
    None
}

/// Ensure IPv4 forwarding is enabled inside an already-running Lima VM, and
/// bounce dockerd if it came up without it.
///
/// dockerd reads `net.ipv4.ip_forward` only at startup. Our provisioning
/// installs the HWE kernel (forcing a reboot) and the auto-recovery paths
/// below restart the VM; if dockerd comes up before the value is 1 it caches
/// "disabled" and prints "IPv4 forwarding is disabled. Networking will not
/// work." for its whole lifetime. Flipping the sysctl afterwards does NOT
/// clear that — only a `systemctl restart docker` makes dockerd re-read it.
///
/// So we persist a drop-in (applied early on future boots, before dockerd)
/// and, only when the live value is currently 0, set it and restart dockerd.
/// Gating on the current value keeps this a no-op — no container-network
/// blip — on the common already-healthy boot. Best-effort: a failure here is
/// logged, not fatal.
#[cfg(target_os = "macos")]
async fn ensure_ip_forward(name: &str) {
    use tokio::process::Command;
    use tokio::time::{Duration, timeout};
    // Persist via a drop-in (survives reboot, applied by systemd-sysctl before
    // dockerd on future boots). Only touch the live value / restart dockerd
    // when forwarding is actually off — see the doc comment above.
    let script = "echo 'net.ipv4.ip_forward=1' > /etc/sysctl.d/99-orca-forward.conf; \
                  if [ \"$(cat /proc/sys/net/ipv4/ip_forward)\" != \"1\" ]; then \
                  sysctl -w net.ipv4.ip_forward=1; \
                  systemctl restart docker 2>/dev/null || true; \
                  fi";
    // Hard cap so a wedged VM can't make `limactl shell` block forever. Callers
    // also fire-and-forget (`tokio::spawn`) so even a 30-second stall here
    // can't delay daemon startup or the connect path.
    let fut = Command::new("limactl")
        .env("PATH", lima_path_env())
        // No `--workdir`: matches the established `limactl shell <vm> sudo
        // sh -c …` pattern used elsewhere (k8s.rs, environment.rs). Lima is
        // brew-installed and unpinned, so we avoid depending on any flag that
        // a given Homebrew `lima` version might not have.
        .args(["shell", name, "sudo", "sh", "-c", script])
        .output();
    let result = match timeout(Duration::from_secs(30), fut).await {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!(
                "Lima VM '{name}': enabling IPv4 forwarding timed out after 30s — VM unresponsive, skipping"
            );
            return;
        }
    };
    match result {
        Ok(o) if o.status.success() => {
            tracing::debug!("Lima VM '{name}': IPv4 forwarding ensured");
        }
        Ok(o) => tracing::warn!(
            "Lima VM '{name}': enabling IPv4 forwarding returned {}: {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => {
            tracing::warn!("Lima VM '{name}': enabling IPv4 forwarding failed to spawn: {e}")
        }
    }
}

/// Ensure the SME vector extension is masked for the next boot of an
/// already-running Lima VM on Apple M4/M5 hosts.
///
/// Virtualization.framework advertises SME/SME2 to guests but does not
/// execute it correctly; runtime CPU dispatch in SIMD libraries then picks
/// SME paths and dies with SIGILL — most visibly libyuv in Chromium, which
/// crashes every tab that plays video ("Aw, Snap! SIGILL"). Masking via
/// `arm64.nosme` makes those libraries fall back to NEON.
///
/// A kernel cmdline change cannot take effect on a live system, so this only
/// persists the grub.d drop-in; it becomes active on the VM's next restart
/// (daemon recovery, host reboot, or app-driven restart). Guarded to be a
/// no-op on hosts without SME and when the drop-in already exists.
/// Best-effort: a failure here is logged, not fatal.
#[cfg(target_os = "macos")]
async fn ensure_sme_masked(name: &str) {
    use tokio::process::Command;
    use tokio::time::{Duration, timeout};
    let script = "if grep -qw sme /proc/cpuinfo && [ ! -f /etc/default/grub.d/99-orca-nosme.cfg ]; then \
                  echo 'GRUB_CMDLINE_LINUX=\"$GRUB_CMDLINE_LINUX arm64.nosme\"' > /etc/default/grub.d/99-orca-nosme.cfg; \
                  update-grub; \
                  fi";
    let fut = Command::new("limactl")
        .env("PATH", lima_path_env())
        .args(["shell", name, "sudo", "sh", "-c", script])
        .output();
    let result = match timeout(Duration::from_secs(60), fut).await {
        Ok(r) => r,
        Err(_) => {
            tracing::warn!("Lima VM '{name}': SME mask check timed out after 60s — VM unresponsive, skipping");
            return;
        }
    };
    match result {
        Ok(o) if o.status.success() => {
            tracing::debug!("Lima VM '{name}': SME mask ensured");
        }
        Ok(o) => tracing::warn!(
            "Lima VM '{name}': ensuring SME mask returned {}: {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => {
            tracing::warn!("Lima VM '{name}': ensuring SME mask failed to spawn: {e}")
        }
    }
}

/// Make the VM repair its filesystem at boot and show its boot on the console
/// Orca reads, instead of waiting at a prompt nobody sees (see
/// `orca_core::vm_boot`). Applied live; a no-op once in place. Best-effort.
#[cfg(target_os = "macos")]
async fn ensure_boot_safety(name: &str) {
    use tokio::process::Command;
    use tokio::time::{Duration, timeout};
    let script = orca_core::vm_boot::boot_safety_script();
    let fut = Command::new("limactl")
        .env("PATH", lima_path_env())
        .args(["shell", name, "sudo", "sh", "-c", &script])
        .output();
    match timeout(Duration::from_secs(90), fut).await {
        Ok(Ok(o)) if o.status.success() => tracing::debug!("Lima VM '{name}': boot safety ensured"),
        Ok(Ok(o)) => tracing::warn!(
            "Lima VM '{name}': ensuring boot safety returned {}: {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Ok(Err(e)) => tracing::warn!("Lima VM '{name}': ensuring boot safety failed to spawn: {e}"),
        Err(_) => tracing::warn!("Lima VM '{name}': ensuring boot safety timed out"),
    }
}

/// Start the containers an abrupt VM stop killed: when Docker starts again
/// it marks them exited with code 255, at that moment (after `since`).
#[cfg(target_os = "macos")]
async fn start_killed_containers(docker: &bollard::Docker, since: chrono::DateTime<chrono::Utc>) {
    let filters = std::collections::HashMap::from([("status".to_string(), vec!["exited".to_string()])]);
    let Ok(list) = docker
        .list_containers(Some(bollard::container::ListContainersOptions {
            all: true,
            filters,
            ..Default::default()
        }))
        .await
    else {
        return;
    };
    for c in list {
        let Some(id) = c.id else { continue };
        let Ok(info) = docker
            .inspect_container(&id, None::<bollard::container::InspectContainerOptions>)
            .await
        else {
            continue;
        };
        let state = info.state.unwrap_or_default();
        let killed_now = state.exit_code == Some(255)
            && state
                .finished_at
                .as_deref()
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .is_some_and(|t| t >= since);
        if killed_now {
            match docker.start_container::<String>(&id, None).await {
                Ok(()) => tracing::info!("Started {id} again: the VM's abrupt stop had killed it"),
                Err(e) => tracing::debug!("Could not start {id} again: {e}"),
            }
        }
    }
}

/// Converge an already-running Lima VM onto the static gvisor-usernet config
/// (see `orca_static_usernet_script`), applying it live without a recreate.
///
/// This is what lets us change the guest network by editing `ORCA_SLIRP_NETWORK`
/// and shipping an Orca update: the script writes the drop-in and bounces
/// networkd **only when the on-disk content differs**, so it's a silent no-op in
/// steady state and re-applies after a config change. It rides `limactl shell`
/// over AF_VSOCK, which works even when the guest's IP network is down — so it
/// can rescue a VM already hung on the oversized-DHCP path, live.
///
/// Gen-2 (vsock) VMs only: legacy 24.04 VMs have no vsock (so `limactl shell`
/// there rides the VPN-breakable TCP path) and this transport swap is untested
/// on them; they're steered to Recreate elsewhere. Best-effort: logged, not fatal.
#[cfg(target_os = "macos")]
async fn ensure_static_usernet(name: &str) {
    use tokio::process::Command;
    use tokio::time::{Duration, timeout};

    // Detect Gen-2 from lima.yaml (cheap) and skip everything else.
    let home = std::env::var("HOME").unwrap_or_default();
    let lima_yaml = format!("{home}/.lima/{name}/lima.yaml");
    match tokio::fs::read_to_string(&lima_yaml).await {
        Ok(c) if c.contains("overVsock: true") => {}
        _ => return,
    }

    let script = format!(
        "set -eu\n{}",
        orca_backend_common::environment::orca_static_usernet_script()
    );
    let fut = Command::new("limactl")
        .env("PATH", lima_path_env())
        .args(["shell", name, "sudo", "sh", "-c", &script])
        .output();
    match timeout(Duration::from_secs(30), fut).await {
        Ok(Ok(o)) if o.status.success() => {
            tracing::debug!("Lima VM '{name}': static usernet ensured");
        }
        Ok(Ok(o)) => tracing::warn!(
            "Lima VM '{name}': ensuring static usernet returned {}: {}",
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Ok(Err(e)) => {
            tracing::warn!("Lima VM '{name}': ensuring static usernet failed to spawn: {e}")
        }
        Err(_) => {
            tracing::warn!("Lima VM '{name}': ensuring static usernet timed out after 30s — VM unresponsive, skipping")
        }
    }
}

/// Containers that were running when Orca restarted its VM to change its
/// config, started again by [`finalize_lima_runtime`].
#[cfg(target_os = "macos")]
static RUNNING_BEFORE_RESTART: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(target_os = "macos")]
async fn note_running_containers(vm_name: &str) {
    let home = std::env::var("HOME").unwrap_or_default();
    let socket = format!("{home}/.lima/{vm_name}/sock/docker.sock");
    let Ok(docker) = bollard::Docker::connect_with_socket(&socket, 10, bollard::API_DEFAULT_VERSION) else {
        return;
    };
    let Ok(list) = docker
        .list_containers(None::<bollard::container::ListContainersOptions<String>>)
        .await
    else {
        return;
    };
    let ids: Vec<String> = list.into_iter().filter_map(|c| c.id).collect();
    tracing::info!(
        "Lima VM '{vm_name}': {} containers running before the restart",
        ids.len()
    );
    *RUNNING_BEFORE_RESTART.lock().unwrap() = ids;
}

/// Whether a Lima config forwards the guest's 0.0.0.0 ports to the host: a
/// `portForwards` entry with `guestIP` 0.0.0.0, `guestIPMustBeZero`, and no
/// `ignore`. Read as YAML: `limactl edit` writes `guestIP: 0.0.0.0` without
/// quotes, which a text match for the quoted form never saw, so every
/// reconcile added the rule again and restarted the VM for it.
#[cfg(target_os = "macos")]
fn has_zero_port_forward(yaml: &str) -> bool {
    let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(yaml) else {
        return false;
    };
    doc.get("portForwards")
        .and_then(|p| p.as_sequence())
        .is_some_and(|rules| {
            rules.iter().any(|r| {
                r.get("guestIP").and_then(|v| v.as_str()) == Some("0.0.0.0")
                    && r.get("guestIPMustBeZero").and_then(|v| v.as_bool()) == Some(true)
                    && r.get("ignore").and_then(|v| v.as_bool()) != Some(true)
            })
        })
}

/// Extract a Lima VM name from a forwarded docker socket path of the form
/// `~/.lima/<vm>/sock/docker.sock`. Returns `None` for non-Lima sockets
/// (Docker Desktop, Colima, …) so callers only self-heal actual Lima VMs.
#[cfg(target_os = "macos")]
fn lima_vm_from_socket(socket_path: &str) -> Option<String> {
    let after = socket_path.split("/.lima/").nth(1)?;
    let vm = after.split('/').next()?;
    (!vm.is_empty()).then(|| vm.to_string())
}

/// Apply VM-up side effects (currently: ensure IPv4 forwarding) and wrap the
/// Docker handle in a runtime. Funnels every success path in
/// `connect_via_lima` so the self-heal can't be forgotten on a new branch.
#[cfg(target_os = "macos")]
async fn finalize_lima_runtime(
    name: &str,
    docker: bollard::Docker,
    started: Option<chrono::DateTime<chrono::Utc>>,
) -> Arc<orca_backend_common::BollardRuntime> {
    // Orca started the VM: what ran when it stopped abruptly (a crash, a
    // power cut; a Mac shutting down stops it properly) comes back, as it
    // does after Orca's own restarts.
    if let Some(since) = started {
        let d = docker.clone();
        tokio::spawn(async move { start_killed_containers(&d, since).await });
    }
    // Start again what ran before Orca restarted the VM (restart policies
    // already brought some back; starting a running container is a no-op).
    let before = std::mem::take(&mut *RUNNING_BEFORE_RESTART.lock().unwrap());
    if !before.is_empty() {
        let d = docker.clone();
        tokio::spawn(async move {
            for id in before {
                if let Err(e) = d.start_container::<String>(&id, None).await {
                    tracing::debug!("Could not start {id} again after the VM restart: {e}");
                }
            }
        });
    }
    // Fire-and-forget — same rationale as the native-connect arm above: a
    // wedged `limactl shell` here must not block `connect_via_lima` from
    // returning, since that would stall daemon startup.
    let vm = name.to_string();
    tokio::spawn(async move {
        ensure_ip_forward(&vm).await;
        ensure_sme_masked(&vm).await;
        ensure_boot_safety(&vm).await;
        ensure_static_usernet(&vm).await;
    });
    let home = std::env::var("HOME").unwrap_or_default();
    Arc::new(
        orca_backend_common::BollardRuntime::new(docker).with_socket(format!("{home}/.lima/{name}/sock/docker.sock")),
    )
}

/// Bring up Lima and return a working runtime. Handles the
/// post-host-reboot case: capture limactl errors, force-recover on
/// failure, then retry once.
#[cfg(target_os = "macos")]
async fn connect_via_lima() -> Option<Arc<orca_backend_common::BollardRuntime>> {
    use orca_core::vm_boot;
    // Whoever holds the VM connects when it's up: the daemon's startup, or
    // the app's reconnect if it came first.
    let Some(_lock) = vm_boot::try_lock_vm() else {
        tracing::info!("Orca's VM is being started or repaired already; not starting it again");
        return None;
    };
    // Children are killed when this is dropped (`kill_on_drop`), so System
    // Health's Repair doesn't wait for a start it's about to undo.
    tokio::select! {
        rt = bring_up_lima() => rt,
        _ = vm_boot::wanted_elsewhere() => {
            tracing::info!("System Health is working on Orca's VM; recovery stops here");
            None
        }
    }
}

#[cfg(target_os = "macos")]
async fn bring_up_lima() -> Option<Arc<orca_backend_common::BollardRuntime>> {
    let (name, status) = find_lima_vm().await?;
    tracing::info!("Found Lima VM '{name}' (status: {status})");

    // A host agent but no Running VM: a start is underway, maybe one a
    // previous daemon began. Let it finish before stopping anything.
    if status != "Running" && orca_core::vm_boot::host_agent_running(name) {
        tracing::info!("Lima VM '{name}': its host agent runs; waiting for the boot underway");
        // That start began when its host agent did.
        let started = std::fs::metadata(orca_core::vm_boot::vm_dir(name).join("ha.pid"))
            .and_then(|m| m.modified())
            .map(chrono::DateTime::<chrono::Utc>::from)
            .unwrap_or_else(|_| chrono::Utc::now());
        if let Some(docker) = wait_for_lima_docker(name, 90).await {
            return Some(finalize_lima_runtime(name, docker, Some(started)).await);
        }
        tracing::warn!("Lima VM '{name}': the boot underway didn't bring Docker up in 3 minutes");
    }

    let is_running = status == "Running";
    let was_reconfigured = reconcile_lima_config(name, is_running).await;

    // If the VM is already Running and we made no changes, just wait for
    // the socket — no need to invoke `limactl start`.
    if is_running && !was_reconfigured {
        if let Some(docker) = wait_for_lima_docker(name, 15).await {
            return Some(finalize_lima_runtime(name, docker, None).await);
        }
        // Running but socket isn't responsive — fall through to recovery.
        tracing::warn!("Lima VM '{name}' reports Running but Docker socket is unresponsive");
    } else {
        tracing::info!("Starting Lima VM '{name}'...");
    }

    // Containers killed by the VM stopping are marked exited from here on.
    let started = chrono::Utc::now();
    match lima_start(name).await {
        Ok(()) => {
            if let Some(docker) = wait_for_lima_docker(name, 15).await {
                return Some(finalize_lima_runtime(name, docker, Some(started)).await);
            }
            tracing::warn!("Lima VM '{name}': start succeeded but Docker socket never became responsive");
        }
        Err(e) => {
            tracing::error!("Lima VM '{name}': start failed: {e}");
        }
    }

    // Tier 2: force-stop, remove the forwarded docker.sock + ha.sock,
    // retry. Handles the common "have to `lima delete orca` after boot"
    // symptom — usually a stale ha.pid + stale forwarded docker.sock.
    lima_force_recover(name).await;
    match lima_start(name).await {
        Ok(()) => {
            if let Some(docker) = wait_for_lima_docker(name, 15).await {
                tracing::info!("Lima VM '{name}': recovered after force-stop");
                return Some(finalize_lima_runtime(name, docker, Some(started)).await);
            }
            tracing::warn!("Lima VM '{name}': tier-2 start succeeded but socket still down");
        }
        Err(e) => {
            tracing::warn!("Lima VM '{name}': tier-2 start failed: {e}");
        }
    }

    // Tier 3: deep clean — remove every ephemeral state file Lima writes
    // on boot (PID files, sockets, serial logs). Preserves the disk image
    // and lima.yaml, so user data is safe. This is non-destructive but
    // gets us out of states where leftover artifacts from a hard host
    // shutdown confuse Lima into a "Broken" status.
    tracing::warn!("Lima VM '{name}': tier-2 recovery exhausted, deep-cleaning state files");
    lima_force_recover(name).await;
    lima_deep_clean(name);
    match lima_start(name).await {
        Ok(()) => {
            if let Some(docker) = wait_for_lima_docker(name, 15).await {
                tracing::info!("Lima VM '{name}': recovered after deep clean");
                return Some(finalize_lima_runtime(name, docker, Some(started)).await);
            }
            tracing::error!(
                "Lima VM '{name}': deep-clean start succeeded but Docker socket never came up. \
                 The disk image may be corrupt — use the Environment page's repair action."
            );
        }
        Err(e) => {
            tracing::error!(
                "Lima VM '{name}': deep-clean start failed: {e}. \
                 Open the Environment page and click the 'Repair Lima VM' fix."
            );
        }
    }
    None
}

/// Reconcile Lima VM config: ensure port forwarding, mounts, etc. match desired state.
/// Reads ~/.lima/<name>/lima.yaml, checks for required settings, applies fixes via `limactl edit --set`.
/// If the VM is running and changes are needed, it will be stopped and edited.
/// Returns true if changes were applied (caller should restart the VM).
#[cfg(target_os = "macos")]
async fn reconcile_lima_config(vm_name: &str, is_running: bool) -> bool {
    use tokio::process::Command;

    let home = std::env::var("HOME").unwrap_or_default();
    let lima_yaml_path = format!("{home}/.lima/{vm_name}/lima.yaml");
    let path_env = format!(
        "/opt/homebrew/bin:/usr/local/bin:{}",
        std::env::var("PATH").unwrap_or_default()
    );

    let yaml_content = match tokio::fs::read_to_string(&lima_yaml_path).await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!("Cannot read Lima config at {lima_yaml_path}: {e}");
            return false;
        }
    };

    // A Gen-2 VM is the Ubuntu 26.04 + vsock base (image URL carries "26.04"
    // and the "resolute" codename). Gen-1 is the legacy 24.04 + HWE-kernel VM.
    // The two need *different* reconciles — the HWE-kernel patch is right for
    // Gen-1 and actively wrong for Gen-2 (26.04 ships kernel 7.0), while the
    // vsock-SSH assertion is right for Gen-2 and wrong for Gen-1 (systemd 255,
    // no AF_VSOCK). Getting this wrong churned Gen-2 VMs through an endless
    // stop/edit/start cycle (the HWE string never matched, so the patch was
    // judged "missing" on every pass) and re-injected a 24.04 kernel install
    // into a 26.04 VM. Beyond being wrong, each spurious warm restart re-snapshots
    // the host resolver — behind a VPN that's another chance to hit the oversized
    // search-domain DHCP hang — so de-churning is itself a mitigation.
    let is_gen2 = yaml_content.contains("26.04") || yaml_content.contains("resolute");

    // Define desired config patches and how to detect them.
    // Each entry: (description, already_present, set_expression)
    let mut patches: Vec<(&str, bool, &str)> = vec![
        (
            "port forwarding (0.0.0.0 → host)",
            has_zero_port_forward(&yaml_content),
            r#".portForwards += [{"guestIP": "0.0.0.0", "guestIPMustBeZero": true, "guestPortRange": [1, 65535], "hostIP": "127.0.0.1", "proto": "tcp"}]"#,
        ),
        (
            "/Volumes mount",
            yaml_content.contains("/Volumes"),
            r#".mounts += [{"location": "/Volumes", "writable": true}]"#,
        ),
        (
            "/private mount",
            yaml_content.contains("/private"),
            r#".mounts += [{"location": "/private", "writable": true}]"#,
        ),
        (
            // Mask SME on Apple M4/M5 hosts: VZ advertises it to guests but
            // misexecutes it; SIMD libs (libyuv in Chromium) die with SIGILL
            // on every video. Runtime-guarded (grep sme), so it's a no-op on
            // other hosts and safe for both generations. See ensure_sme_masked()
            // for the live-VM heal.
            "SME mask provision script (M4/M5 video SIGILL)",
            yaml_content.contains("arm64.nosme"),
            r##".provision += [{"mode": "system", "script": "#!/bin/bash\nset -eu\nif grep -qw sme /proc/cpuinfo && [ ! -f /etc/default/grub.d/99-orca-nosme.cfg ]; then\n  echo 'GRUB_CMDLINE_LINUX=\"$GRUB_CMDLINE_LINUX arm64.nosme\"' > /etc/default/grub.d/99-orca-nosme.cfg\n  update-grub\nfi\n"}]"##,
        ),
    ];

    if is_gen2 {
        // Assert vsock SSH so a config rewrite (this function, a resource
        // change, a manual `limactl edit`) can't silently drop the VM back onto
        // the TCP SSH port forward that a mesh VPN breaks. `=` is idempotent, so
        // once present this never re-fires — no restart churn on a healthy VM.
        patches.push((
            "vsock SSH transport (.ssh.overVsock)",
            yaml_content.contains("overVsock: true"),
            ".ssh.overVsock = true",
        ));
    } else {
        // Legacy Gen-1 (24.04) only: idmapped VirtioFS mounts need kernel 6.12+,
        // so keep the HWE-kernel install. The presence check stops this from
        // re-appending on every pass.
        patches.push((
            "HWE kernel provision script",
            yaml_content.contains("linux-generic-hwe"),
            r##".provision += [{"mode": "system", "script": "#!/bin/bash\nset -eu\nif ! dpkg -l linux-generic-hwe-24.04 2>/dev/null | grep -q ^ii; then\n  apt-get update -qq && apt-get install -y -qq linux-generic-hwe-24.04\nfi\n"}]"##,
        ));
    }

    // Also remove the broken `ignore: true` rule, if it's there.
    if yaml_content.contains("ignore: true") {
        patches.push((
            "removing the broken 'ignore: true' port forwarding rule",
            false,
            r#".portForwards = [.portForwards[] | select(.ignore != true)]"#,
        ));
    }

    let missing: Vec<(&str, &str)> = patches
        .iter()
        .filter(|(_, present, _)| !present)
        .map(|(desc, _, expr)| (*desc, *expr))
        .collect();
    // A patch that failed before (or never shows in lima.yaml) isn't tried
    // again: each try restarts the VM. System Health lists it instead.
    let version = env!("CARGO_PKG_VERSION");
    let mut reconcile_state = lima::load_state();
    let needed = lima::plan_patches(&mut reconcile_state, vm_name, version, &missing);
    if needed.is_empty() {
        lima::save_state(&reconcile_state);
        tracing::debug!("Lima VM '{vm_name}' config is up to date");
        return false;
    }

    tracing::info!("Lima VM '{vm_name}' config needs updates:");
    for (desc, _) in &needed {
        tracing::info!("  - Missing: {desc}");
    }

    // If running, stop first — limactl edit requires a stopped VM. Try a
    // graceful stop, but fall back to --force if the VM is wedged: a
    // half-stopped VM still has a lima.yaml lock and the subsequent
    // `limactl edit` would fail too.
    if is_running {
        tracing::info!("Stopping Lima VM '{vm_name}' to apply config updates...");
        // Containers without a restart policy don't come back by themselves:
        // note what runs now, and start it again once the VM is up.
        note_running_containers(vm_name).await;
        let stop_ok = matches!(
            Command::new("limactl")
                .env("PATH", &path_env)
                .args(["stop", vm_name])
                .output()
                .await,
            Ok(o) if o.status.success()
        );
        if !stop_ok {
            tracing::warn!("Lima VM '{vm_name}': graceful stop failed, forcing");
            let _ = Command::new("limactl")
                .env("PATH", &path_env)
                .args(["stop", "--force", vm_name])
                .output()
                .await;
        }
        // This is an Orca-initiated restart: clear the host-agent sockets the
        // way a full host reboot does for free, so the coming `limactl start`
        // re-derives a clean vsock transport instead of tripping over stale
        // state left by the warm stop.
        remove_stale_lima_sockets(vm_name);
    }

    // Apply each missing patch, and note how it went.
    for (desc, set_expr) in &needed {
        let output = Command::new("limactl")
            .env("PATH", &path_env)
            .args(["edit", vm_name, "--set", set_expr])
            .output()
            .await;
        let error = match output {
            Ok(o) if o.status.success() => {
                tracing::info!("Applied: {desc}");
                None
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr);
                tracing::warn!("Failed to apply {desc}: {stderr}");
                Some(
                    stderr
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("limactl edit failed")
                        .trim()
                        .to_string(),
                )
            }
            Err(e) => {
                tracing::warn!("Failed to run limactl edit for {desc}: {e}");
                Some(format!("couldn't run limactl edit: {e}"))
            }
        };
        lima::record_patch(&mut reconcile_state, vm_name, version, desc, set_expr, error);
    }
    lima::save_state(&reconcile_state);

    // The VM will be started by the caller (the existing start logic)
    tracing::info!("Lima VM '{vm_name}' config updated — VM will be started next");
    true
}

/// Background scheduler that runs scheduled container actions.
/// Checks every 60 seconds if any schedule is due.
async fn run_scheduler(state: Arc<state::AppState>) {
    tracing::info!("Scheduler started");

    // Track schedules whose build tasks are still running so we don't spawn
    // a second build for the same schedule while the first is in-flight.
    // Without this guard, a build taking longer than the 60-second poll
    // interval would pile up on each tick.
    let in_flight_builds: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>> =
        Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new()));

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;

        // Snapshot schedules from the in-memory config so we don't stall
        // a tokio worker on disk I/O and so we see the same view of
        // schedules other handlers are mutating through `state.config`.
        let schedules = state.config.lock().await.schedules.clone();

        // Schedules are in the machine's local time, as people write them.
        let now = chrono::Local::now();

        for schedule in &schedules {
            if !schedule.enabled {
                continue;
            }

            let cron_schedule = match cron_expr::parse(&schedule.cron) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(
                        "Invalid cron expression '{}' for schedule '{}': {e}",
                        schedule.cron,
                        schedule.name
                    );
                    continue;
                }
            };

            // Check if the schedule should have fired in the last 60 seconds
            let last_run = schedule
                .last_run
                .and_then(|ts| chrono::DateTime::<chrono::Utc>::from_timestamp(ts as i64, 0))
                .map(|t| t.with_timezone(&chrono::Local));

            let should_run = cron_schedule
                .after(&(now - chrono::Duration::seconds(61)))
                .take(1)
                .any(|next| next <= now && last_run.map(|lr| next > lr).unwrap_or(true));

            if !should_run {
                continue;
            }

            tracing::info!(
                "Scheduler: executing '{}' — {:?} on '{}'",
                schedule.name,
                schedule.action,
                schedule.container
            );

            if schedule.action == orca_core::config::ScheduledActionKind::Build {
                // Skip if a previous build for this schedule is still
                // running. This is cheap — we re-check on every tick.
                {
                    let in_flight = in_flight_builds.lock().await;
                    if in_flight.contains(&schedule.id) {
                        tracing::info!("Scheduler: skipping '{}' — previous build still running", schedule.name);
                        continue;
                    }
                }
                // Handle build action: trigger a build target from orca.yaml
                if let Some(ref target_name) = schedule.build_target {
                    tracing::info!(
                        "Scheduler: triggering build target '{target_name}' for '{}'",
                        schedule.name
                    );
                    // Scan stack directories for build targets. Both the
                    // directory listing and the per-file reads are
                    // synchronous stdlib calls, so do them off the tokio
                    // worker pool to avoid stalling unrelated tasks.
                    let target_name_owned = target_name.clone();
                    let found: Option<(String, String, String, std::collections::HashMap<String, String>)> =
                        tokio::task::spawn_blocking(move || {
                            let base = dirs::config_dir()
                                .unwrap_or_else(|| std::path::PathBuf::from("."))
                                .join("orca")
                                .join("stacks");
                            let mut found = None;
                            if let Ok(entries) = std::fs::read_dir(&base) {
                                for entry in entries.flatten() {
                                    let path = entry.path();
                                    if path.is_dir() {
                                        let yaml_path = path.join("orca.yaml");
                                        if yaml_path.exists()
                                            && let Ok(content) = std::fs::read_to_string(&yaml_path)
                                            && let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&content)
                                            && let Some(builds) = yaml.get("builds").and_then(|v| v.as_sequence())
                                        {
                                            for item in builds {
                                                if item.get("name").and_then(|v| v.as_str())
                                                    == Some(target_name_owned.as_str())
                                                {
                                                    let ctx =
                                                        item.get("context").and_then(|v| v.as_str()).unwrap_or(".");
                                                    let tag = item.get("tag").and_then(|v| v.as_str()).unwrap_or("");
                                                    let dockerfile = item
                                                        .get("dockerfile")
                                                        .and_then(|v| v.as_str())
                                                        .unwrap_or("Dockerfile");
                                                    let mut args = std::collections::HashMap::new();
                                                    if let Some(args_map) =
                                                        item.get("args").and_then(|v| v.as_mapping())
                                                    {
                                                        for (k, v) in args_map {
                                                            if let (Some(key), Some(val)) = (k.as_str(), v.as_str()) {
                                                                args.insert(key.to_string(), val.to_string());
                                                            }
                                                        }
                                                    }
                                                    let context_path = if ctx.starts_with('/') {
                                                        std::path::PathBuf::from(ctx)
                                                    } else {
                                                        path.join(ctx)
                                                    };
                                                    found = Some((
                                                        context_path.to_string_lossy().to_string(),
                                                        tag.to_string(),
                                                        dockerfile.to_string(),
                                                        args,
                                                    ));
                                                    break;
                                                }
                                            }
                                        }
                                        if found.is_some() {
                                            break;
                                        }
                                    }
                                }
                            }
                            found
                        })
                        .await
                        .unwrap_or(None);
                    if let Some((context_path, tag, dockerfile, args)) = found {
                        let record = crate::build_manager::start_build(
                            &tag,
                            &context_path,
                            &dockerfile,
                            args,
                            orca_core::build::BuildSource::Scheduled,
                        )
                        .await;
                        let build_id = record.id.clone();
                        let rt = state.rt().await;
                        let events_tx = state.events_tx.clone();
                        // Mark this schedule as in-flight BEFORE spawning so
                        // the next scheduler tick sees it immediately.
                        in_flight_builds.lock().await.insert(schedule.id.clone());
                        let schedule_id = schedule.id.clone();
                        let in_flight_clone = in_flight_builds.clone();
                        tokio::spawn(async move {
                            use orca_core::image::ImageManager;
                            match ImageManager::build(
                                rt.as_ref(),
                                &context_path,
                                Some(dockerfile.as_str()),
                                Some(tag.as_str()),
                                Some(std::collections::HashMap::new()),
                            )
                            .await
                            {
                                Ok(mut rx) => {
                                    let mut had_error = false;
                                    let mut error_msg: Option<String> = None;
                                    let mut image_id: Option<String> = None;
                                    while let Some(progress) = rx.recv().await {
                                        let line = progress.stream.trim_end();
                                        if !line.is_empty() {
                                            crate::build_manager::append_log(&build_id, line);
                                        }
                                        if let Some(ref err) = progress.error {
                                            had_error = true;
                                            error_msg = Some(err.clone());
                                        }
                                        if let Some(id) = progress.stream.trim().strip_prefix("Successfully built ") {
                                            image_id = Some(id.trim().to_string());
                                        }
                                    }
                                    let status = if had_error {
                                        orca_core::build::BuildStatus::Failed
                                    } else {
                                        orca_core::build::BuildStatus::Success
                                    };
                                    crate::build_manager::update_build(&build_id, status.clone(), image_id, error_msg)
                                        .await;
                                    let _ = events_tx.send(orca_core::event::Event {
                                        timestamp: chrono::Utc::now().to_rfc3339(),
                                        kind: orca_core::event::EventKind::BuildCompleted {
                                            id: build_id,
                                            tag,
                                            success: status == orca_core::build::BuildStatus::Success,
                                        },
                                    });
                                }
                                Err(e) => {
                                    crate::build_manager::update_build(
                                        &build_id,
                                        orca_core::build::BuildStatus::Failed,
                                        None,
                                        Some(e.to_string()),
                                    )
                                    .await;
                                    let _ = events_tx.send(orca_core::event::Event {
                                        timestamp: chrono::Utc::now().to_rfc3339(),
                                        kind: orca_core::event::EventKind::BuildCompleted {
                                            id: build_id,
                                            tag,
                                            success: false,
                                        },
                                    });
                                }
                            }
                            // Always clear the in-flight marker so the next
                            // scheduler tick will spawn another build.
                            in_flight_clone.lock().await.remove(&schedule_id);
                        });
                        tracing::info!("Scheduler: build '{}' started", schedule.name);
                    } else {
                        tracing::warn!("Scheduler: build target '{target_name}' not found in any orca.yaml");
                    }
                } else {
                    tracing::warn!("Scheduler: build action without build_target in '{}'", schedule.name);
                }
            } else {
                use orca_core::config::ScheduledActionKind;
                use orca_core::runtime::ContainerRuntime;
                let rt = state.rt().await;
                let result = match schedule.action {
                    ScheduledActionKind::Start => rt.as_ref().start_container(&schedule.container).await,
                    ScheduledActionKind::Stop => rt.as_ref().stop_container(&schedule.container, 10).await,
                    ScheduledActionKind::Restart => {
                        let _ = rt.as_ref().stop_container(&schedule.container, 10).await;
                        rt.as_ref().start_container(&schedule.container).await
                    }
                    ScheduledActionKind::Build => {
                        // Handled in the `if schedule.action == Build` branch above.
                        tracing::warn!("Scheduler: unexpected Build reached action dispatch");
                        continue;
                    }
                    ScheduledActionKind::Unknown => {
                        tracing::warn!("Unknown schedule action in '{}'", schedule.name);
                        continue;
                    }
                };

                match result {
                    Ok(_) => tracing::info!("Scheduler: '{}' completed successfully", schedule.name),
                    Err(e) => tracing::error!("Scheduler: '{}' failed: {e}", schedule.name),
                }
            }

            // Update last_run timestamp through the shared config lock so
            // we don't race with handlers that are mutating other fields.
            {
                let mut cfg = state.config.lock().await;
                if let Some(s) = cfg.schedules.iter_mut().find(|s| s.id == schedule.id) {
                    s.last_run = Some(now.timestamp() as u64);
                }
                if let Err(e) = cfg.save() {
                    tracing::error!("Scheduler: failed to save last_run for '{}': {e}", schedule.name);
                }
            }
        }
    }
}

/// A listening socket child processes don't inherit. Tokio's (mio's) are
/// inheritable on Windows, so every `wsl.exe` the daemon starts would hold
/// the port too, and the keepalive (which outlives the daemon) would keep it
/// from starting again. std's are made with `WSA_FLAG_NO_HANDLE_INHERIT`.
pub(crate) fn listen(addr: impl std::net::ToSocketAddrs) -> std::io::Result<tokio::net::TcpListener> {
    let l = std::net::TcpListener::bind(addr)?;
    l.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(l)
}

/// The address `--bind` names: an IPv4 or IPv6 address (brackets optional)
/// or `localhost`.
fn bind_addr(bind: &str, port: u16) -> anyhow::Result<SocketAddr> {
    let host = bind.trim().trim_start_matches('[').trim_end_matches(']');
    let ip: std::net::IpAddr = if host.eq_ignore_ascii_case("localhost") {
        std::net::Ipv4Addr::LOCALHOST.into()
    } else {
        host.parse()
            .map_err(|_| anyhow::anyhow!("--bind '{bind}' is not an IP address or localhost"))?
    };
    Ok(SocketAddr::new(ip, port))
}

#[cfg(all(test, target_os = "macos"))]
mod reconcile_tests {
    use super::has_zero_port_forward;

    #[test]
    fn sees_the_port_forward_as_limactl_writes_it() {
        let unquoted = "portForwards:\n- guestSocket: \"/run/user/{{.UID}}/docker.sock\"\n  hostSocket: \"{{.Dir}}/sock/docker.sock\"\n- guestIP: 0.0.0.0\n  guestIPMustBeZero: true\n  guestPortRange:\n  - 1\n  - 65535\n  hostIP: 127.0.0.1\n  proto: tcp\n";
        assert!(has_zero_port_forward(unquoted));
        assert!(has_zero_port_forward(
            &unquoted.replace("guestIP: 0.0.0.0", "guestIP: \"0.0.0.0\"")
        ));
        assert!(!has_zero_port_forward(
            &unquoted.replace("proto: tcp", "proto: tcp\n  ignore: true")
        ));
        assert!(!has_zero_port_forward(
            "portForwards:\n- guestSocket: /x\n  hostSocket: /y\n"
        ));
        assert!(!has_zero_port_forward("mounts: []\n"));
        // The user's own VM config.
        if let Ok(home) = std::env::var("HOME")
            && let Ok(real) = std::fs::read_to_string(format!("{home}/.lima/orca/lima.yaml"))
        {
            assert!(has_zero_port_forward(&real));
        }
    }
}

#[cfg(test)]
mod bind_tests {
    use super::bind_addr;

    #[test]
    fn bind_accepts_localhost_and_ipv6() {
        assert_eq!(bind_addr("localhost", 9477).unwrap().to_string(), "127.0.0.1:9477");
        assert_eq!(bind_addr("::1", 9477).unwrap().to_string(), "[::1]:9477");
        assert_eq!(bind_addr("[::]", 9477).unwrap().to_string(), "[::]:9477");
        assert_eq!(bind_addr("0.0.0.0", 1).unwrap().to_string(), "0.0.0.0:1");
        assert!(bind_addr("example.com", 1).is_err());
    }
}
