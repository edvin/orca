use orca_core::environment::*;
use std::process::Stdio;
use tokio::process::Command;
use tokio::sync::OnceCell;

/// Cached container CLI detection result.
static CLI_CELL: OnceCell<&'static str> = OnceCell::const_new();

/// Detect the container CLI command — prefers docker, falls back to podman.
/// The result is cached after the first call.
fn extended_path() -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    format!("/usr/local/bin:/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/sbin:{current}")
}

/// Minimum Lima version Orca's macOS setup is verified against. Lima 2.0
/// (released 2025-11-06) is the first release whose VZ + usernet SSH bring-up
/// we've confirmed works with our `limactl create` config; older 1.x can hang
/// at "Waiting for port …:22" forever. Bumping this is a deliberate, tested
/// release decision — keep it a compiled-in constant, not runtime config, so
/// it can't drift from the code that actually drives Lima.
const MIN_LIMA: (u32, u32, u32) = (2, 0, 0);

/// Generation of Orca's Lima VM definition. Bump whenever the VM's base image
/// or host↔guest transport changes in a way an existing VM can't acquire
/// without a rebuild. Stamped into a host-side marker on create; on reuse a VM
/// whose marker is missing or lower than this is offered an upgrade-Recreate
/// (works even when the VM is unreachable — it's a host-side file, not a guest
/// probe), and this auto-covers every future base change too.
/// - Gen 1: pre-vsock Ubuntu 24.04 (HWE-kernel hack, gvisor *usernet IP* path —
///   breaks under a mesh VPN like NetBird/Tailscale).
/// - Gen 2: Ubuntu 26.04 LTS + vsock SSH (VPN-immune AF_VSOCK transport).
const ORCA_VM_GENERATION: u32 = 2;

/// Parse `limactl --version` output (e.g. "limactl version 2.0.0") into a
/// (major, minor, patch) tuple. Tolerates a leading `v` and pre-release
/// suffixes ("2.1.0-rc.1" → (2,1,0)). Returns None if no dotted version found.
fn parse_lima_version(s: &str) -> Option<(u32, u32, u32)> {
    for tok in s.split_whitespace() {
        let t = tok.trim_start_matches('v');
        let mut parts = t.split('.');
        let (Some(a), Some(b)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(major), Ok(minor)) = (a.parse::<u32>(), b.parse::<u32>()) else {
            continue;
        };
        // Patch may carry a suffix ("0-rc1") or be absent entirely.
        let patch = parts
            .next()
            .and_then(|p| p.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|p| p.parse::<u32>().ok())
            .unwrap_or(0);
        return Some((major, minor, patch));
    }
    None
}

/// Path to the marker file recording which Lima version created an instance.
/// Co-located inside the instance dir so it's deleted with the VM (and
/// re-stamped on recreate). Used to detect a stale VM built by an older Lima.
fn lima_marker_path(vm: &str) -> Option<std::path::PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(
        std::path::Path::new(&home)
            .join(".lima")
            .join(vm)
            .join("orca-created-by"),
    )
}

/// Path to the marker recording which Orca VM generation built an instance.
/// Co-located in the instance dir so it's deleted with the VM and re-stamped on
/// recreate. A missing marker means a pre-tracking (gen 1) VM.
fn lima_generation_path(vm: &str) -> Option<std::path::PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(
        std::path::Path::new(&home)
            .join(".lima")
            .join(vm)
            .join("orca-vm-generation"),
    )
}

/// Read the Orca VM generation stamped for `vm`. Returns 1 (the pre-tracking
/// base) when the marker is absent or unparseable, so an old VM is always
/// treated as upgradeable rather than silently assumed current.
fn lima_vm_generation(vm: &str) -> u32 {
    lima_generation_path(vm)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(1)
}

// ---- Orca's Lima VM `--set` overrides (shared by both `limactl create` sites
// so the config can't drift between them).

/// Forward all 127.0.0.1-bound guest ports to the host, matching Docker
/// Desktop's localhost behavior.
const ORCA_PORT_FORWARDS: &str = r#".portForwards += [{"guestIP": "0.0.0.0", "guestIPMustBeZero": true, "guestPortRange": [1, 65535], "hostIP": "127.0.0.1", "proto": "tcp"}]"#;

/// Bind-mount the host's /Volumes and /private into the guest (writable).
const ORCA_MOUNTS: &str =
    r#".mounts += [{"location": "/Volumes", "writable": true}, {"location": "/private", "writable": true}]"#;

/// Pin the guest to Ubuntu 26.04 LTS (one image per arch; Lima picks the host's).
/// Why this base: systemd 259 (>=256) lets Lima carry SSH + the docker-socket
/// forward over **AF_VSOCK** (`.ssh.overVsock`) — a hypervisor channel that an
/// IP-layer mesh VPN (NetBird/Tailscale/WireGuard) cannot intercept, unlike the
/// gvisor *usernet IP* path 24.04 was stuck on (24.04 = systemd 255, one short).
/// And kernel 7.0 has native idmapped overlayfs, so the old HWE-kernel apt
/// install (the source of the 0.46.9 boot hang) is no longer needed.
const ORCA_IMAGES: &str = r#".images = [{"location": "https://cloud-images.ubuntu.com/releases/resolute/release/ubuntu-26.04-server-cloudimg-arm64.img", "arch": "aarch64"}, {"location": "https://cloud-images.ubuntu.com/releases/resolute/release/ubuntu-26.04-server-cloudimg-amd64.img", "arch": "x86_64"}]"#;

/// Use vsock for SSH (and thus the docker-socket forward). Auto-engages on a
/// systemd-256+ guest; set explicitly to document intent and the VPN rationale.
const ORCA_SSH_OVER_VSOCK: &str = ".ssh.overVsock = true";

/// Path of the static usernet drop-in inside the guest.
const ORCA_SLIRP_NETWORK_PATH: &str = "/etc/systemd/network/05-orca-slirp.network";

/// Desired content of the static usernet drop-in — the **single source of truth**
/// for the guest's gvisor-slirp interface, shared by create-time provisioning
/// (`orca_provision_setarg`) and the daemon's live self-heal
/// (`orca_static_usernet_script` → `ensure_static_usernet`).
///
/// Why static: behind a mesh VPN (NetBird) the host's `/etc/resolv.conf` search
/// list is huge; Lima injects it verbatim into the guest's DHCP OFFER (option
/// 119; `gvproxy.go` reads it unconditionally — no size budget, no lima.yaml
/// knob, and the vz driver hard-codes MTU 1500 so it can't be widened). The
/// oversized OFFER fragments, the guest's raw-socket DHCP client never
/// reassembles it, `eth0` gets no IP, and Lima hangs on "Waiting for …:22" (a
/// host reboot masks it — the VM boots before the VPN — but a warm restart with
/// the VPN up hits it every time). Pinning the interface to Lima's OWN slirp
/// constants (guest .15, gateway .2, hostResolver DNS .3 — fixed in Lima's
/// `pkg/networks/const.go`, per-VM-private, so this collides with nothing)
/// removes DHCP from the boot path entirely.
///
/// **To change the guest network later:** edit this content and ship an Orca
/// update. `ensure_static_usernet` rewrites the file in place and bounces
/// networkd only when the content differs, so every existing VM converges on the
/// next daemon connect — no recreate. (networkd bounces are safe: the control
/// channel is AF_VSOCK, not IP.)
const ORCA_SLIRP_NETWORK: &str = "[Match]\nName=eth* en*\nType=ether\n\n[Network]\nDHCP=no\nAddress=192.168.5.15/24\nGateway=192.168.5.2\nDNS=192.168.5.3\nDNS=192.168.5.2\n";

/// SME-mask step (Apple M4/M5): VZ advertises SME/SME2 to guests but misexecutes
/// it, so SIMD libraries (libyuv in Chromium) pick SME paths and die with SIGILL
/// on every video. `arm64.nosme` forces a NEON fallback. Guarded on `grep sme`,
/// so it's a no-op elsewhere. Mirrors `ensure_sme_masked` and the reconcile patch.
const ORCA_SME_MASK_SCRIPT: &str = "if grep -qw sme /proc/cpuinfo && [ ! -f /etc/default/grub.d/99-orca-nosme.cfg ]; then\n  echo 'GRUB_CMDLINE_LINUX=\"$GRUB_CMDLINE_LINUX arm64.nosme\"' > /etc/default/grub.d/99-orca-nosme.cfg\n  update-grub\nfi\n";

/// Idempotent shell fragment that writes [`ORCA_SLIRP_NETWORK`] and bounces
/// networkd **only when the on-disk content changed** (so it's a no-op in steady
/// state, and re-applies automatically after a config change ships). Shared by
/// create-time provisioning and the daemon self-heal so the two can't drift.
/// First Docker Engine release without the rootless `/version` leak: before
/// it, every `GET /version` left a connection to rootlesskit's API socket open
/// inside dockerd (~50 KB each) until the VM ran out of memory (moby
/// 96c900310).
pub const ROOTLESS_LEAK_FIXED_IN: (u32, u32, u32) = (29, 9, 1);

/// Whether Docker Engine `version` (as `/version` or `docker info` reports it,
/// e.g. "29.5.3") has the rootless `/version` leak. Unparseable: no.
pub fn engine_has_rootless_leak(version: &str) -> bool {
    let mut parts = version.trim().trim_start_matches('v').split(['.', '-', '+']);
    let mut next = || parts.next().and_then(|p| p.parse::<u32>().ok());
    match (next(), next(), next()) {
        (Some(a), Some(b), c) => (a, b, c.unwrap_or(0)) < ROOTLESS_LEAK_FIXED_IN,
        _ => false,
    }
}

/// Docker Engine version inside Orca's Lima VM when it is rootless and has the
/// `/version` leak, i.e. when the "Update Docker Engine" fix applies. Asks
/// the VM's socket for `/info`, which doesn't hit `/version` and doesn't need
/// a `docker` command on this Mac.
#[cfg(target_os = "macos")]
async fn lima_engine_needing_update(vm: &str) -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let docker = engine_at(&format!("{home}/.lima/{vm}/sock/docker.sock")).await?;
    let info = tokio::time::timeout(std::time::Duration::from_secs(5), docker.info())
        .await
        .ok()?
        .ok()?;
    let version = info.server_version?;
    let rootless = info
        .security_options
        .unwrap_or_default()
        .iter()
        .any(|o| o.contains("name=rootless"));
    (rootless && engine_has_rootless_leak(&version)).then_some(version)
}

pub fn orca_static_usernet_script() -> String {
    format!(
        "F={path}\nT=$(mktemp)\ncat > $T <<'ORCA_NET_EOF'\n{content}ORCA_NET_EOF\nif ! cmp -s $T $F; then\n  install -m 0644 $T $F\n  systemctl enable systemd-networkd >/dev/null 2>&1 || true\n  systemctl restart systemd-networkd >/dev/null 2>&1 || true\nfi\nrm -f $T\n",
        path = ORCA_SLIRP_NETWORK_PATH,
        content = ORCA_SLIRP_NETWORK,
    )
}

/// Full `mode: system` provision script: IPv4 forwarding + SME mask + boot
/// safety (`vm_boot::boot_safety_script`) + static usernet. Idempotent — Lima re-runs `system` provision on every boot, from the
/// local cidata mount in its own `boot.sh`, *before* and independent of guest
/// networking (so it still runs on the exact boot where DHCP is hung). Composed
/// from the shared pieces above so create-time and the daemon self-heals share
/// one definition.
fn orca_provision_script() -> String {
    format!(
        "#!/bin/bash\nset -eu\necho 'net.ipv4.ip_forward=1' > /etc/sysctl.d/99-orca-forward.conf\n{sme}{boot}{net}",
        sme = ORCA_SME_MASK_SCRIPT,
        boot = orca_core::vm_boot::boot_safety_script(),
        net = orca_static_usernet_script(),
    )
}

/// The `limactl --set` expression that appends our provision to lima.yaml.
/// `serde_json` does the JSON string escaping, so [`orca_provision_script`] stays
/// readable (real newlines, no hand-escaped `\n`).
fn orca_provision_setarg() -> String {
    let v = serde_json::json!([{ "mode": "system", "script": orca_provision_script() }]);
    format!(".provision += {v}")
}

const BYTES_PER_GIB: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct LimaMemoryDefault {
    pub memory_gib: u32,
    pub host_memory_gib: Option<u32>,
}

/// Pick a first-run Lima VM size from the Mac's physical RAM.
///
/// The VM should be big enough for normal compose stacks, but small Macs must
/// keep enough memory for macOS and the GUI. Larger machines get a better
/// default than the old flat 8 GiB without making first launch surprisingly
/// greedy.
pub fn recommended_lima_memory_gib(host_memory_gib: u32) -> u32 {
    if host_memory_gib == 0 {
        return 8;
    }

    let half = (host_memory_gib / 2).clamp(4, 16);
    let leave_for_host = host_memory_gib.saturating_sub(2).max(2);
    half.min(leave_for_host)
}

fn bytes_to_gib_ceil(bytes: u64) -> Option<u32> {
    if bytes == 0 {
        return None;
    }
    Some(bytes.div_ceil(BYTES_PER_GIB).min(u32::MAX as u64) as u32)
}

pub async fn detect_lima_memory_default() -> LimaMemoryDefault {
    let host_memory_gib = run_cmd("sysctl", &["-n", "hw.memsize"])
        .await
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .and_then(bytes_to_gib_ceil);

    LimaMemoryDefault {
        memory_gib: host_memory_gib.map(recommended_lima_memory_gib).unwrap_or(8),
        host_memory_gib,
    }
}

fn describe_lima_memory_default(default: LimaMemoryDefault) -> String {
    match default.host_memory_gib {
        Some(host_memory_gib) => format!(
            "    VM memory: {} GiB (detected {} GiB on this Mac).\n",
            default.memory_gib, host_memory_gib
        ),
        None => format!(
            "    VM memory: {} GiB (could not detect host memory; using fallback).\n",
            default.memory_gib
        ),
    }
}

async fn detect_cli() -> &'static str {
    CLI_CELL
        .get_or_init(|| async {
            let path = extended_path();
            if Command::new("docker")
                .arg("--version")
                .env("PATH", &path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .is_ok_and(|s| s.success())
            {
                return "docker";
            }
            if Command::new("podman")
                .arg("--version")
                .env("PATH", &path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .is_ok_and(|s| s.success())
            {
                return "podman";
            }
            "docker" // default
        })
        .await
}

/// Detect the current platform.
fn detect_platform() -> String {
    if cfg!(target_os = "linux") {
        "linux".to_string()
    } else if cfg!(target_os = "macos") {
        "macos".to_string()
    } else if cfg!(target_os = "windows") {
        "windows".to_string()
    } else {
        "unknown".to_string()
    }
}

/// Run a command and capture its stdout. Returns Ok(stdout) on success.
pub async fn run_cmd(program: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(program);
    // Use piped stdin (not null) — wsl.exe on Windows exits immediately with null stdin.
    // We drop the stdin handle right away so the child sees EOF, not a blocked pipe.
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Extend PATH to include common binary locations. App bundles on macOS
    // have a minimal PATH, but this is harmless on all platforms.
    let current_path = std::env::var("PATH").unwrap_or_default();
    let extended = format!(
        "/usr/local/bin:/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/sbin:{}",
        current_path
    );
    cmd.env("PATH", &extended);
    // Dropped (a timeout, below): the command goes too.
    cmd.kill_on_drop(true);

    let child = cmd.spawn().map_err(|e| e.to_string())?;
    let result = child.wait_with_output().await.map_err(|e| e.to_string())?;

    let stdout = decode_output(&result.stdout);
    let stderr = decode_output(&result.stderr);
    // Combine stdout and stderr so we never lose output
    let combined = if stderr.trim().is_empty() {
        stdout.trim().to_string()
    } else if stdout.trim().is_empty() {
        stderr.trim().to_string()
    } else {
        format!("{}\n{}", stdout.trim(), stderr.trim())
    };

    if result.status.success() {
        Ok(combined)
    } else {
        Err(if combined.is_empty() {
            format!("exit code {}", result.status.code().unwrap_or(-1))
        } else {
            combined
        })
    }
}

/// [`run_cmd`], given up (and the command killed) after `secs` seconds.
pub async fn run_cmd_timeout(program: &str, args: &[&str], secs: u64) -> Result<String, String> {
    tokio::time::timeout(std::time::Duration::from_secs(secs), run_cmd(program, args))
        .await
        .unwrap_or_else(|_| Err(format!("no answer in {secs}s")))
}

/// Run a command and stream its output line by line to a sender.
/// Returns the exit status.
pub async fn run_cmd_streaming(
    program: &str,
    args: &[&str],
    tx: &tokio::sync::mpsc::Sender<String>,
) -> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let current_path = std::env::var("PATH").unwrap_or_default();
    let extended = format!(
        "/usr/local/bin:/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/sbin:{}",
        current_path
    );
    cmd.env("PATH", &extended);

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;

    // Drop stdin so the child sees EOF
    drop(child.stdin.take());

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    // Track when the last output line was sent, for heartbeat
    let last_output = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let update_last = |ts: &std::sync::Arc<std::sync::atomic::AtomicU64>| {
        ts.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            std::sync::atomic::Ordering::Relaxed,
        );
    };
    update_last(&last_output);

    // Read stdout and stderr concurrently, sending lines as they come
    let tx2 = tx.clone();
    let last2 = last_output.clone();
    let stdout_task = tokio::spawn(async move {
        if let Some(out) = stdout {
            let mut reader = BufReader::new(out).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                update_last(&last2);
                // Tee to the daemon log: the GUI stream is ephemeral, so this
                // is the only durable record of what limactl/apt actually did.
                tracing::info!(target: "fix_stream", "[out] {line}");
                let _ = tx2.send(line).await;
            }
        }
    });

    let tx3 = tx.clone();
    let last3 = last_output.clone();
    let stderr_task = tokio::spawn(async move {
        if let Some(err) = stderr {
            let mut reader = BufReader::new(err).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                update_last(&last3);
                tracing::info!(target: "fix_stream", "[err] {line}");
                let _ = tx3.send(line).await;
            }
        }
    });

    // Heartbeat: send a dot every 5 seconds if no output has been produced
    let tx_heartbeat = tx.clone();
    let last_hb = last_output.clone();
    let heartbeat = tokio::spawn(async move {
        let mut elapsed = 0u64;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            elapsed += 5;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let last = last_hb.load(std::sync::atomic::Ordering::Relaxed);
            if now - last >= 4 {
                let msg = match elapsed {
                    0..=30 => "    ...".to_string(),
                    31..=60 => format!("    Still working... ({elapsed}s)"),
                    61..=120 => format!("    Still working... ({elapsed}s) — installing packages"),
                    _ => format!("    Still working... ({elapsed}s) — this can take a few minutes on first run"),
                };
                if tx_heartbeat.send(msg).await.is_err() {
                    break;
                }
            }
        }
    });

    // Overall timeout: 30 minutes. Install scripts can be long but should
    // never hang indefinitely; bound the wait so a stuck subprocess can't
    // pin this task forever.
    const OVERALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);
    let drain = async {
        let _ = stdout_task.await;
        let _ = stderr_task.await;
    };
    if tokio::time::timeout(OVERALL_TIMEOUT, drain).await.is_err() {
        heartbeat.abort();
        let _ = child.start_kill();
        return Err(format!("command timed out after {}s", OVERALL_TIMEOUT.as_secs()));
    }
    heartbeat.abort();

    let status = child.wait().await.map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("exit code {}", status.code().unwrap_or(-1)))
    }
}

/// Run a fix action with streaming output to a sender.
pub async fn run_fix_streaming(action: &str, tx: tokio::sync::mpsc::Sender<String>) -> anyhow::Result<()> {
    let send = |msg: String| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(msg).await;
        }
    };

    tracing::info!("run_fix_streaming: action={action}");
    match action {
        "install_docker" => {
            // Windows: Orca's own WSL distro (see `wsl`), not the user's.
            #[cfg(target_os = "windows")]
            {
                let say = |m: String| {
                    let _ = tx.try_send(m);
                };
                crate::wsl::create(&say).await?;
            }

            #[cfg(not(target_os = "windows"))]
            {
                send(">>> Running Docker install script...".into()).await;
                run_cmd_streaming("sh", &["-c", "curl -fsSL https://get.docker.com | sh"], &tx)
                    .await
                    .map_err(|e| anyhow::anyhow!("Install failed: {e}"))?;
                send("\nDocker installed successfully!".into()).await;
            }
        }
        #[cfg(target_os = "windows")]
        "setup_wsl_engine" | "repair_wsl_engine" | "recreate_wsl_engine" => {
            let say = |m: String| {
                let _ = tx.try_send(m);
            };
            match action {
                "repair_wsl_engine" => crate::wsl::repair(&say).await?,
                "recreate_wsl_engine" => {
                    send(format!(
                        ">>> Removing the {} distro and everything in it",
                        crate::wsl::DISTRO
                    ))
                    .await;
                    crate::wsl::remove().await.ok();
                    crate::wsl::create(&say).await?
                }
                _ if crate::wsl::exists().await => crate::wsl::repair(&say).await?,
                _ => crate::wsl::create(&say).await?,
            }
        }
        "install_docker_linux" => {
            send(">>> Installing Docker on Linux...".into()).await;
            send("    Running: curl -fsSL https://get.docker.com | sudo sh\n".into()).await;

            // The Docker install script needs root. Use sudo -S which reads
            // password from stdin (will fail if sudo requires password without
            // NOPASSWD, but that's expected for a desktop app).
            // First try without password (NOPASSWD configured or already cached)
            let result = run_cmd_streaming("sh", &["-c", "curl -fsSL https://get.docker.com | sudo -n sh"], &tx).await;

            match result {
                Ok(_) => {
                    send("\n>>> Adding user to docker group...".into()).await;
                    let user = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
                    let _ = run_cmd("sudo", &["-n", "usermod", "-aG", "docker", &user]).await;
                    send(format!("    Added {user} to docker group")).await;

                    send("\n>>> Starting Docker service...".into()).await;
                    let _ = run_cmd("sudo", &["-n", "systemctl", "start", "docker"]).await;
                    let _ = run_cmd("sudo", &["-n", "systemctl", "enable", "docker"]).await;

                    send(">>> Verifying...".into()).await;
                    match run_cmd("docker", &["--version"]).await {
                        Ok(v) => send(format!("{v}\n\nDocker installed successfully!\n\nYou may need to log out and back in for group changes to take effect.")).await,
                        Err(e) => send(format!("Verification failed: {e}")).await,
                    }
                }
                Err(e) => {
                    send(format!("\nInstall script failed: {e}\n")).await;
                    send("This likely means sudo requires a password.\n".into()).await;
                    send("Please install Docker manually by running in a terminal:\n".into()).await;
                    send("  curl -fsSL https://get.docker.com | sudo sh\n".into()).await;
                    send("  sudo usermod -aG docker $USER\n".into()).await;
                    send("  sudo systemctl start docker\n".into()).await;
                    send("\nThen restart Orca Desktop.".into()).await;
                    anyhow::bail!("Docker install requires sudo access. See instructions above.");
                }
            }
        }
        "install_podman_linux" => {
            send(">>> Installing Podman on Linux...\n".into()).await;
            // Detect package manager
            if run_cmd("apt", &["--version"]).await.is_ok() {
                send(">>> Using apt...\n".into()).await;
                run_cmd_streaming("sudo", &["-n", "apt", "install", "-y", "podman"], &tx)
                    .await
                    .map_err(|e| anyhow::anyhow!("apt install failed (sudo may require password): {e}"))?;
            } else if run_cmd("dnf", &["--version"]).await.is_ok() {
                send(">>> Using dnf...\n".into()).await;
                run_cmd_streaming("sudo", &["-n", "dnf", "install", "-y", "podman"], &tx)
                    .await
                    .map_err(|e| anyhow::anyhow!("dnf install failed: {e}"))?;
            } else if run_cmd("pacman", &["--version"]).await.is_ok() {
                send(">>> Using pacman...\n".into()).await;
                run_cmd_streaming("sudo", &["-n", "pacman", "-S", "--noconfirm", "podman"], &tx)
                    .await
                    .map_err(|e| anyhow::anyhow!("pacman install failed: {e}"))?;
            } else {
                anyhow::bail!("No supported package manager found. Install podman manually.");
            }
            send("\nPodman installed successfully!".into()).await;
        }
        "install_nvidia_toolkit" => {
            send(">>> Installing NVIDIA Container Toolkit...\n".into()).await;

            #[cfg(target_os = "windows")]
            {
                send("Installing inside Orca's WSL distro...\n".into()).await;
                let script = r#"
                    curl -fsSL https://nvidia.github.io/libnvidia-container/gpgkey | gpg --dearmor -o /usr/share/keyrings/nvidia-container-toolkit-keyring.gpg 2>/dev/null && \
                    curl -s -L https://nvidia.github.io/libnvidia-container/stable/deb/nvidia-container-toolkit.list | \
                        sed 's#deb https://#deb [signed-by=/usr/share/keyrings/nvidia-container-toolkit-keyring.gpg] https://#g' | \
                        tee /etc/apt/sources.list.d/nvidia-container-toolkit.list > /dev/null && \
                    apt-get update && apt-get install -y nvidia-container-toolkit && \
                    nvidia-ctk runtime configure --runtime=docker && \
                    systemctl restart docker
                "#;
                run_cmd_streaming(
                    "wsl",
                    &["-d", "orca", "-u", "root", "--exec", "bash", "-c", script],
                    &tx,
                )
                .await
                .map_err(|e| anyhow::anyhow!("NVIDIA Container Toolkit installation failed: {e}"))?;
            }

            #[cfg(not(target_os = "windows"))]
            {
                let script = r#"
                    curl -fsSL https://nvidia.github.io/libnvidia-container/gpgkey | sudo gpg --dearmor -o /usr/share/keyrings/nvidia-container-toolkit-keyring.gpg 2>/dev/null && \
                    curl -s -L https://nvidia.github.io/libnvidia-container/stable/deb/nvidia-container-toolkit.list | \
                        sed 's#deb https://#deb [signed-by=/usr/share/keyrings/nvidia-container-toolkit-keyring.gpg] https://#g' | \
                        sudo tee /etc/apt/sources.list.d/nvidia-container-toolkit.list > /dev/null && \
                    sudo apt-get update && sudo apt-get install -y nvidia-container-toolkit && \
                    sudo nvidia-ctk runtime configure --runtime=docker && \
                    sudo systemctl restart docker
                "#;
                run_cmd_streaming("bash", &["-c", script], &tx)
                    .await
                    .map_err(|e| anyhow::anyhow!("NVIDIA Container Toolkit installation failed: {e}"))?;
            }

            send("\n>>> NVIDIA Container Toolkit installed!\n".into()).await;
            send(">>> Waiting for Docker to come back online...\n".into()).await;

            // Docker was restarted as part of the install — wait for it to be ready
            for i in 0..15 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let check = {
                    #[cfg(target_os = "windows")]
                    {
                        run_cmd("wsl", &["-d", "orca", "-u", "root", "--exec", "docker", "info"]).await
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        run_cmd("docker", &["info"]).await
                    }
                };
                if check.is_ok() {
                    send("    Docker is back online.\n".into()).await;
                    break;
                }
                if i % 3 == 2 {
                    send(format!("    Waiting... ({}s)\n", (i + 1) * 2)).await;
                }
            }

            send("\n>>> Done! Close this dialog to restart Orca and reconnect.\n".into()).await;
            send("    Then restart any Ollama containers to use GPU acceleration.\n".into()).await;
        }
        "setup_docker_macos" => {
            send(">>> Setting up Docker on macOS via Lima\n".into()).await;
            send("    This will create a lightweight Linux VM using Apple Virtualization.\n".into()).await;

            // Step 1: Check/install Homebrew
            send(">>> Step 1/5: Checking Homebrew...\n".into()).await;
            if run_cmd("brew", &["--version"]).await.is_err() {
                send("    Homebrew not found. Installing...\n".into()).await;
                let brew_result = run_cmd_streaming(
                    "sh", &["-c", "/bin/bash -c \"$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)\""],
                    &tx
                ).await;
                if let Err(e) = brew_result {
                    send(format!("\n    Homebrew installation failed: {e}\n")).await;
                    send("    Install Homebrew manually: https://brew.sh\n".into()).await;
                    anyhow::bail!("Homebrew is required. Install it from https://brew.sh");
                }
                send("    Homebrew installed.\n".into()).await;
            } else {
                send("    Homebrew is installed.\n".into()).await;
            }

            // Step 2: Install Lima + Docker CLI + Docker Compose
            send(">>> Step 2/5: Installing Lima, Docker CLI, and Compose...\n".into()).await;
            // Capture the version, don't just check presence: brew `install`
            // is a no-op when limactl already exists, so a pre-existing (often
            // years-old) Lima is never bumped unless we `upgrade` it below.
            let lima_version = run_cmd("limactl", &["--version"])
                .await
                .ok()
                .and_then(|s| parse_lima_version(&s));
            // Homebrew's docker, compose and buildx also where Docker Desktop's
            // answer: they leave with Docker Desktop, and Orca runs them.
            let cli_needs = docker_cli_needs().await;

            {
                let mut packages = Vec::new();
                if lima_version.is_none() {
                    packages.push("lima");
                }
                packages.extend(cli_needs.formulae());

                if packages.is_empty() {
                    send("    Lima, Docker CLI, Compose, and Buildx already installed.\n".into()).await;
                } else {
                    send(format!("    Installing: {}\n", packages.join(", "))).await;
                    let install_result =
                        run_cmd_streaming("brew", &[&["install"][..], &packages.to_vec()].concat(), &tx).await;
                    if let Err(e) = install_result {
                        send(format!("\n    brew install failed: {e}\n")).await;
                        // Next to Docker Desktop, Homebrew's docker can fail on
                        // files Desktop's cask linked (shell completions, say).
                        // With Lima there and Desktop's docker answering, carry
                        // on with Desktop's: the Docker CLI check offers Set up
                        // once Docker Desktop is gone.
                        if run_cmd("limactl", &["--version"]).await.is_ok() && docker_cli_answers().await {
                            send(
                                "    Docker Desktop's docker still works, so setup carries on with it.\n    \
                                 Once Docker Desktop is gone, System Health offers to set up Homebrew's.\n"
                                    .into(),
                            )
                            .await;
                        } else {
                            anyhow::bail!("Failed to install Lima/Docker via Homebrew: {e}");
                        }
                    }

                    // Compose and buildx as CLI plugins (`docker compose`, `docker buildx`)
                    for line in link_brew_plugins(&cli_needs.plugins()).await {
                        send(format!("    {line}\n")).await;
                    }

                    send("    Installation complete.\n".into()).await;
                }
            }

            // Ensure Lima meets the minimum version we test against. A
            // pre-existing limactl below MIN is the silent cause of VMs that
            // boot but never become reachable ("Waiting for port …:22"), so
            // upgrade it explicitly — brew `install` above would have skipped it.
            if let Some(cur) = lima_version
                && cur < MIN_LIMA
            {
                send(format!(
                    "    Lima {}.{}.{} is older than the required {}.{}.{} — upgrading...\n",
                    cur.0, cur.1, cur.2, MIN_LIMA.0, MIN_LIMA.1, MIN_LIMA.2
                ))
                .await;
                if let Err(e) = run_cmd_streaming("brew", &["upgrade", "lima"], &tx).await {
                    send(format!("\n    brew upgrade lima failed: {e}\n")).await;
                    anyhow::bail!("Failed to upgrade Lima via Homebrew: {e}");
                }
            }
            // Re-verify after any install/upgrade. Refuse to proceed on a Lima
            // below MIN rather than create a VM that may never become reachable.
            match run_cmd("limactl", &["--version"])
                .await
                .ok()
                .and_then(|s| parse_lima_version(&s))
            {
                Some(v) if v >= MIN_LIMA => {
                    send(format!("    Lima {}.{}.{} OK.\n", v.0, v.1, v.2)).await;
                }
                Some(v) => {
                    anyhow::bail!(
                        "Orca requires Lima >= {}.{}.{}, but found {}.{}.{}. \
                         Run `brew update && brew upgrade lima`, then try again.",
                        MIN_LIMA.0,
                        MIN_LIMA.1,
                        MIN_LIMA.2,
                        v.0,
                        v.1,
                        v.2
                    );
                }
                None => {
                    anyhow::bail!("Lima is not available after install. Install it with `brew install lima`.");
                }
            }

            // Step 3: Create Lima VM with Docker
            send(">>> Step 3/5: Creating Lima VM with Docker...\n".into()).await;

            // Check if a Lima VM already exists
            let existing_vms = run_cmd("limactl", &["list", "--format", "{{.Name}}"])
                .await
                .unwrap_or_default();
            let has_orca_vm = existing_vms.lines().any(|l| {
                let name = l.trim();
                name == "orca" || name == "docker" || name == "default"
            });
            // Determine the VM name — prefer "orca", fall back to existing
            let vm_name = if existing_vms.lines().any(|l| l.trim() == "orca") {
                "orca"
            } else if existing_vms.lines().any(|l| l.trim() == "docker") {
                "docker" // Legacy name from earlier versions
            } else {
                "orca"
            };

            if has_orca_vm {
                send(format!("    Lima VM '{}' already exists.\n", vm_name)).await;
                // Surface a stale instance (built by an older Lima) — it can
                // boot but never become reachable. We never auto-delete; the
                // user chooses Recreate.
                if let Some(p) = lima_marker_path(vm_name) {
                    match std::fs::read_to_string(&p).ok().and_then(|s| parse_lima_version(&s)) {
                        Some(v) if v < MIN_LIMA => {
                            send(format!(
                                "    Note: this VM was created by Lima {}.{}.{}, older than the \
                                 required {}.{}.{}. If Docker doesn't come up below, use Recreate \
                                 to rebuild it.\n",
                                v.0, v.1, v.2, MIN_LIMA.0, MIN_LIMA.1, MIN_LIMA.2
                            ))
                            .await;
                        }
                        None => {
                            send(
                                "    Note: this VM predates Orca version tracking. If Docker \
                                 doesn't come up below, use Recreate to rebuild it.\n"
                                    .into(),
                            )
                            .await;
                        }
                        _ => {}
                    }
                }
                // Independently of the Lima-binary version, flag a VM built on an
                // older Orca base (pre-26.04/pre-vsock). It still works without a
                // VPN, so we never auto-rebuild — just point at Recreate.
                if lima_vm_generation(vm_name) < ORCA_VM_GENERATION {
                    send(
                        "    Note: this VM uses an older base (pre-Ubuntu 26.04, no vsock). It \
                         works without a VPN, but for VPN-immune networking use Recreate to \
                         rebuild it on the current base.\n"
                            .into(),
                    )
                    .await;
                }
            } else {
                send("    Creating 'orca' VM with Apple Virtualization...\n".into()).await;
                send("    This downloads a Linux image (Ubuntu 26.04 LTS) and installs Docker.\n".into()).await;
                let lima_memory_default = detect_lima_memory_default().await;
                let lima_memory_arg = format!("--memory={}", lima_memory_default.memory_gib);
                send(describe_lima_memory_default(lima_memory_default)).await;
                send("    First-time setup takes 3-5 minutes.\n\n".into()).await;

                // Create the VM. Args shared with the non-streaming run_fix path
                // via the ORCA_* constants so the two can't drift. 26.04 + vsock
                // is what lets the host↔guest channel survive a mesh VPN.
                let orca_provision = orca_provision_setarg();
                let create_result = run_cmd_streaming(
                    "limactl",
                    &[
                        "create",
                        "--name=orca",
                        "--vm-type=vz",
                        "--rosetta",
                        "--mount-writable",
                        "--mount-type=virtiofs",
                        lima_memory_arg.as_str(),
                        "--cpus=4",
                        "--set",
                        ORCA_IMAGES,
                        "--set",
                        ORCA_SSH_OVER_VSOCK,
                        "--set",
                        ORCA_PORT_FORWARDS,
                        "--set",
                        ORCA_MOUNTS,
                        "--set",
                        orca_provision.as_str(),
                        "template:docker",
                    ],
                    &tx,
                )
                .await;

                if let Err(e) = create_result {
                    send(format!("\n    VM creation failed: {e}\n")).await;
                    send(format!(
                        "    Orca requested {} GiB of VM memory. If this Mac is low on memory, \
                         close other apps and try again.\n",
                        lima_memory_default.memory_gib
                    ))
                    .await;
                    anyhow::bail!("Failed to create Lima VM: {e}");
                }
                send("\n    VM created.\n".into()).await;

                // Stamp the Lima version that built this instance so a future
                // setup can detect a stale VM (older Lima) and offer Recreate
                // rather than silently reusing it.
                if let Some(v) = run_cmd("limactl", &["--version"])
                    .await
                    .ok()
                    .and_then(|s| parse_lima_version(&s))
                    && let Some(p) = lima_marker_path("orca")
                {
                    let _ = std::fs::write(&p, format!("{}.{}.{}\n", v.0, v.1, v.2));
                }
                // Stamp the VM generation too, so a future Orca that ships a
                // newer base can detect this VM is outdated and offer an upgrade.
                if let Some(p) = lima_generation_path("orca") {
                    let _ = std::fs::write(&p, format!("{ORCA_VM_GENERATION}\n"));
                }
            }

            // Step 4: Start the VM
            send(">>> Step 4/5: Starting Lima VM...\n".into()).await;

            let start_result = run_cmd_streaming("limactl", &["start", vm_name], &tx).await;

            if let Err(e) = start_result {
                // VM might already be running
                let status = run_cmd("limactl", &["list", "--format", "{{.Name}} {{.Status}}"])
                    .await
                    .unwrap_or_default();
                if !status.contains("Running") {
                    send(format!("\n    Failed to start VM: {e}\n")).await;
                    anyhow::bail!("Failed to start Lima VM: {e}");
                }
            }
            send("    VM is running.\n".into()).await;

            // Reachability gate. A managed/corporate Mac can intercept Lima's VZ
            // host<->guest channel: the VM boots (VZ "running") but the hostagent
            // can never reach guest SSH, so `limactl start` loops "Waiting for
            // port ...:22" to a 10-minute timeout. Detect that here and give an
            // accurate diagnosis instead of grinding through the kernel-reboot
            // and docker-verify steps below — which would otherwise hang on
            // `limactl shell` or leave the UI flooding with 500s. `limactl shell`
            // against an unreachable VM returns "connection refused" promptly, so
            // this probe is bounded (~30s) and won't stall a healthy slow boot.
            send(">>> Checking the VM is reachable...\n".into()).await;
            let mut reachable = false;
            for i in 0..10 {
                if run_cmd("limactl", &["shell", vm_name, "true"]).await.is_ok() {
                    reachable = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                if i % 3 == 2 {
                    send(format!(
                        "    Still waiting for the VM to accept connections... ({}s)\n",
                        (i + 1) * 3
                    ))
                    .await;
                }
            }
            if !reachable {
                send("\n    The VM started but its network never came up — the host can't reach it.\n".into()).await;
                send("    Lima loops on \"Waiting for port ...:22\" because it gates boot readiness on\n".into()).await;
                send("    the guest's usernet (192.168.5.x) SSH, and that network never configured.\n\n".into()).await;
                send("    #1 cause behind a mesh VPN (NetBird/Tailscale/WireGuard): the VPN pushes a\n".into()).await;
                send("    large DNS *search-domain* list, Lima snapshots it at VM start and offers it\n".into()).await;
                send("    over DHCP, and an oversized DHCP reply gets fragmented — the guest's DHCP\n".into()).await;
                send("    client never sees it, so lima0 gets no IP. This is why a restart while the\n".into()).await;
                send("    VPN is up fails but a boot *before* the VPN connects (e.g. after a full\n".into()).await;
                send("    reboot) works.\n\n".into()).await;
                send("    To fix, in order of preference:\n".into()).await;
                send("      - Disconnect the VPN, start the VM, then reconnect the VPN, or\n".into()).await;
                send("      - Temporarily disable the content filter / VPN and run setup again, or\n".into()).await;
                send("      - Ask IT to allow Lima / Virtualization.framework guest networking.\n".into()).await;
                send("    (On managed Macs an EDR/content-filter system extension can cause the same\n".into()).await;
                send("    wall — list them with:  systemextensionsctl list)\n".into()).await;
                anyhow::bail!(
                    "VM started but never became reachable — usernet SSH never came up. Most likely \
                     a mesh VPN's large DNS search-domain list oversized the guest's DHCP reply (boot \
                     the VM with the VPN disconnected), or security/filtering software is blocking \
                     Virtualization.framework guest networking (see `systemextensionsctl list`)"
                );
            }
            send("    VM is reachable.\n".into()).await;

            // (No kernel-activation reboot: the 26.04 base ships kernel 7.0 with
            // native idmapped overlayfs, so the old HWE-kernel install + reboot
            // dance is gone.)

            // Step 5: Configure Docker context to use Lima
            send(">>> Step 5/5: Configuring Docker...\n".into()).await;

            // Lima's docker template auto-configures the socket
            // Set the DOCKER_HOST for the current session and persist it
            let socket_path = format!(
                "{home}/.lima/{vm_name}/sock/docker.sock",
                home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()),
                vm_name = vm_name
            );

            // Wait for socket to appear
            if !std::path::Path::new(&socket_path).exists() {
                send("    Waiting for Docker socket...\n".into()).await;
                for i in 0..15 {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    if std::path::Path::new(&socket_path).exists() {
                        break;
                    }
                    if i % 3 == 2 {
                        send(format!("    Waiting... ({}s)\n", (i + 1) * 2)).await;
                    }
                }
            }

            if std::path::Path::new(&socket_path).exists() {
                send(format!("    Docker socket: {socket_path}\n")).await;

                let cli = host_docker_cli().unwrap_or_else(|| "docker".to_string());
                let _ = configure_lima_context(&cli, &socket_path).await;
                send("    Docker context 'lima-orca' configured.\n".into()).await;
            } else {
                send(format!("    Warning: Docker socket not found at {socket_path}\n")).await;
            }

            // Verify Docker works via the correct socket directly
            send("\n>>> Verifying Docker connection...\n".into()).await;
            match run_cmd(
                "docker",
                &[
                    "-H",
                    &format!("unix://{socket_path}"),
                    "info",
                    "--format",
                    "{{.ServerVersion}}",
                ],
            )
            .await
            {
                Ok(version) => {
                    send(format!("    Docker {} is ready!\n", version.trim())).await;
                    send("\n>>> Setup complete. Orca Desktop is ready to use.\n".into()).await;
                    send("    You can now manage containers, pull images, and deploy apps.\n".into()).await;
                    send("\n    Tip: If you previously used Docker Desktop, you can uninstall it.\n".into()).await;
                    send("    All your existing images and containers will need to be re-created\n".into()).await;
                    send("    in the new Lima-based Docker environment.\n".into()).await;
                }
                Err(e) => {
                    send(format!("    Docker verification failed: {e}\n")).await;
                    send("    The VM is running but Docker inside it never became reachable.\n".into()).await;
                    send("    This is the signature of a stale VM (often one built by an older\n".into()).await;
                    send("    Lima). Wait a minute and restart Orca; if it persists, use the\n".into()).await;
                    send("    'Recreate VM' button on the System Health page to rebuild it.\n".into()).await;
                }
            }
        }
        #[cfg(target_os = "macos")]
        "rescue_lima_orca" => {
            let Some((vm, status)) = find_lima_vm_for_repair().await else {
                anyhow::bail!("No Lima VM to rescue");
            };
            rescue_lima_vm(&vm, &status, &send, &tx).await?;
        }
        #[cfg(target_os = "macos")]
        "repair_lima_orca" => {
            send(">>> Repairing Lima VM\n".into()).await;
            send("    This force-stops the VM, removes stale lock and socket files,\n".into()).await;
            send("    and restarts it. Your containers and images are preserved.\n\n".into()).await;

            let (vm, status) = match find_lima_vm_for_repair().await {
                Some(v) => v,
                None => {
                    send("    No Lima VM found. Use 'Set up Docker' to create one.\n".into()).await;
                    anyhow::bail!("No Lima VM exists to repair");
                }
            };
            let _vm_lock = take_vm_saying(&send).await;
            send(format!(
                ">>> Step 1/4: Stopping Lima VM '{vm}' (current status: {status})\n"
            ))
            .await;
            match stop_lima_vm(&vm).await {
                Ok(()) => send("    Stopped.\n".into()).await,
                Err(e) => send(format!("    Stop reported: {e}\n")).await,
            }

            send(">>> Step 2/4: Removing stale lock and socket files\n".into()).await;
            lima_repair_clean(&vm, &send).await;

            send(format!(">>> Step 3/4: Starting Lima VM '{vm}'\n")).await;
            match run_cmd_streaming("limactl", &["start", "--timeout", "5m", &vm], &tx).await {
                Ok(_) => send("    Start command completed.\n".into()).await,
                Err(e) => {
                    send(format!("\n    Start failed: {e}\n")).await;
                    send("    The disk image or config may be corrupt.\n".into()).await;
                    send("    Use the 'Recreate VM' button on the System Health page to rebuild it.\n".into()).await;
                    send("    (warning: this deletes containers and images).\n".into()).await;
                    anyhow::bail!("limactl start failed: {e}");
                }
            }

            send(">>> Step 4/4: Verifying Docker connection\n".into()).await;
            let home = std::env::var("HOME").unwrap_or_default();
            let socket = format!("{home}/.lima/{vm}/sock/docker.sock");
            let mut ok = false;
            for i in 0..15 {
                if engine_at(&socket).await.is_some() {
                    ok = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                if i % 3 == 2 {
                    send(format!("    Waiting for Docker... ({}s)\n", (i + 1) * 2)).await;
                }
            }
            if ok {
                send("    Docker is reachable. Repair complete.\n".into()).await;
            } else {
                send("    Docker socket did not come up within 30s.\n".into()).await;
                send("    The VM started but Docker inside it isn't responding.\n".into()).await;
                send("    Try again, or use the 'Recreate VM' button on the System Health page.\n".into()).await;
                anyhow::bail!("VM started but Docker socket never became reachable");
            }
        }
        #[cfg(target_os = "macos")]
        "setup_docker_cli" => {
            send(">>> Setting up the docker command for Orca's engine\n".into()).await;
            send("    The VM, containers and images are not touched.\n\n".into()).await;
            let Some((vm, _)) = find_lima_vm_for_repair().await else {
                send("    No Orca VM found. Use 'Set up Docker' first.\n".into()).await;
                anyhow::bail!("No Lima VM to point the docker command at");
            };
            let missing = host_docker_cli_missing(&vm).await.unwrap_or_default();
            if missing.is_empty() {
                send("    Nothing is missing.\n".into()).await;
                return Ok(());
            }
            send(format!("    Missing: {}\n", missing.join(", "))).await;

            let no_cli = missing.contains(&"the docker command");
            let no_compose = no_cli || missing.contains(&"docker compose");
            let no_buildx = no_cli || missing.contains(&"docker buildx");
            if no_cli || no_compose || no_buildx {
                send(">>> Step 1/2: Installing with Homebrew\n".into()).await;
                if run_cmd("brew", &["--version"]).await.is_err() {
                    send("    Homebrew isn't installed. Install it from https://brew.sh, then try again.\n".into())
                        .await;
                    anyhow::bail!("Homebrew is required to install the docker command");
                }
                let mut packages = Vec::new();
                if no_cli {
                    packages.push("docker");
                }
                if no_compose {
                    packages.push("docker-compose");
                }
                if no_buildx {
                    packages.push("docker-buildx");
                }
                send(format!("    brew install {}\n", packages.join(" "))).await;
                if let Err(e) = run_cmd_streaming("brew", &[&["install"][..], &packages].concat(), &tx).await {
                    send(format!("\n    brew install failed: {e}\n")).await;
                    anyhow::bail!("brew install failed: {e}");
                }
                // Docker finds its plugins in ~/.docker/cli-plugins. A link there
                // may still point into an uninstalled Docker.app: replace it.
                let needs = DockerCliNeeds {
                    cli: no_cli,
                    compose: no_compose,
                    buildx: no_buildx,
                };
                for line in link_brew_plugins(&needs.plugins()).await {
                    send(format!("    {line}\n")).await;
                }
            }

            send(">>> Step 2/2: Pointing the lima-orca context at Orca's engine\n".into()).await;
            let Some(cli) = host_docker_cli() else {
                send("    The docker command still isn't there.\n".into()).await;
                anyhow::bail!("docker command not found after installing it");
            };
            // Only when the context is what's missing (asked again now that
            // there's a docker command to ask): whoever keeps another context
            // in use on purpose isn't switched.
            let context_missing = host_docker_cli_missing(&vm)
                .await
                .is_some_and(|m| m.contains(&"the lima-orca context"));
            if context_missing {
                let socket = orca_core::vm_boot::vm_dir(&vm).join("sock/docker.sock");
                if let Err(e) = configure_lima_context(&cli, &socket.to_string_lossy()).await {
                    send(format!("    Couldn't set up the context: {e}\n")).await;
                    anyhow::bail!("docker context setup failed: {e}");
                }
                send("    Context 'lima-orca' is in use.\n".into()).await;
            } else {
                send("    lima-orca already points at Orca's engine; the context in use is left as it is.\n".into())
                    .await;
            }

            match host_docker_cli_missing(&vm).await {
                None => send("\n    The docker command works with Orca's engine.\n".into()).await,
                Some(still) => {
                    send(format!("\n    Still missing: {}\n", still.join(", "))).await;
                    anyhow::bail!("Still missing: {}", still.join(", "));
                }
            }
        }
        #[cfg(target_os = "macos")]
        "recreate_lima_orca" => {
            // Destructive: only ever invoked after explicit user confirmation in
            // the GUI. Deletes the existing VM and rebuilds a fresh one — the
            // fix for a stale instance created by an older Lima that the normal
            // setup path would otherwise reuse as-is (see the "already exists"
            // branch in setup_docker_macos).
            send(">>> Recreating the Docker VM\n".into()).await;
            send("    This permanently deletes the existing Lima VM and builds a fresh one.\n".into()).await;
            send("    Containers, images, and volumes inside it are NOT preserved.\n\n".into()).await;
            // Force-stop first so delete can't fail on a running or wedged VM.
            for name in ["orca", "docker", "default"] {
                let _ = run_cmd("limactl", &["stop", "-f", name]).await;
                let _ = run_cmd("limactl", &["delete", "-f", name]).await;
            }
            send("    Old VM removed. Building a fresh one...\n\n".into()).await;
            // Delegate to the full setup path: it re-checks the Lima version and,
            // with no instance present, creates + starts + verifies a new one.
            // Boxed because this recurses into the same async fn; clone tx so the
            // `send` closure's borrow of it isn't moved out.
            return Box::pin(run_fix_streaming("setup_docker_macos", tx.clone())).await;
        }
        #[cfg(target_os = "macos")]
        "update_docker_engine" => {
            let Some((vm, status)) = find_lima_vm_for_repair().await else {
                send("    No Docker VM found.\n".into()).await;
                anyhow::bail!("No Lima VM to update");
            };
            if status != "Running" {
                send(format!("    VM '{vm}' is {status}. Start it (or Repair it) first.\n")).await;
                anyhow::bail!("VM '{vm}' is not running");
            }
            // Through the VM's socket, not the `docker` command: the check that
            // offers this shows on a Mac without one too.
            let home = std::env::var("HOME").unwrap_or_default();
            let socket = format!("{home}/.lima/{vm}/sock/docker.sock");

            send(format!(
                ">>> Step 1/4: Noting which containers are running in VM '{vm}'\n"
            ))
            .await;
            // Not knowing what runs would leave it stopped after the restart:
            // don't update then.
            let Some(running) = running_container_ids(&socket).await else {
                send("    Docker in the VM doesn't answer. Nothing was changed; try Repair first.\n".into()).await;
                anyhow::bail!("Docker in VM '{vm}' doesn't answer");
            };
            send(format!(
                "    {} running; they'll be started again afterwards.\n",
                running.len()
            ))
            .await;

            send(">>> Step 2/4: Updating Docker Engine packages\n".into()).await;
            let script = "set -e; export DEBIAN_FRONTEND=noninteractive; \
                apt-get update -q; \
                apt-get install -y -q --only-upgrade -o Dpkg::Options::=--force-confold \
                  docker-ce docker-ce-cli docker-ce-rootless-extras containerd.io \
                  docker-buildx-plugin docker-compose-plugin";
            if let Err(e) = run_cmd_streaming("limactl", &["shell", &vm, "--", "sudo", "sh", "-c", script], &tx).await {
                send(format!("\n    Updating failed: {e}\n    Docker was not restarted.\n")).await;
                anyhow::bail!("apt upgrade failed: {e}");
            }

            send(">>> Step 3/4: Restarting Docker\n".into()).await;
            if let Err(e) = run_cmd(
                "limactl",
                &["shell", &vm, "--", "systemctl", "--user", "restart", "docker"],
            )
            .await
            {
                send(format!("    Restart failed: {e}\n")).await;
                anyhow::bail!("restarting rootless dockerd failed: {e}");
            }
            let mut version = None;
            for _ in 0..30 {
                if let Some(v) = engine_version_at(&socket).await {
                    version = Some(v);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            let Some(version) = version else {
                send("    Docker did not come back within 30 s. Try Repair.\n".into()).await;
                anyhow::bail!("Docker did not come back after the update");
            };
            send(format!("    Docker Engine {version} is running.\n")).await;

            send(">>> Step 4/4: Starting the containers that were running\n".into()).await;
            let Some(engine) = engine_at(&socket).await else {
                send("    Docker stopped answering. Try Repair.\n".into()).await;
                anyhow::bail!("Docker stopped answering after the update");
            };
            let now_running = running_container_ids(&socket).await.unwrap_or_default();
            let mut failed = 0;
            for id in running.iter().filter(|id| !now_running.contains(id)) {
                if let Err(e) = engine.start_container::<String>(id, None).await {
                    failed += 1;
                    send(format!("    {}: {e}\n", &id[..12.min(id.len())])).await;
                }
            }
            if failed > 0 {
                send(format!("    {failed} container(s) could not be started; see above.\n")).await;
            } else {
                send(format!("    All {} containers are running again.\n", running.len())).await;
            }
            if engine_has_rootless_leak(&version) {
                let (a, b, c) = ROOTLESS_LEAK_FIXED_IN;
                send(format!(
                    "\n    The newest Docker Engine available for this VM is {version}, older than \
                     {a}.{b}.{c}; the leak isn't fixed yet. Try again once a newer release is out.\n"
                ))
                .await;
            }
        }
        // For all other actions, fall back to non-streaming run_fix
        _ => {
            send(format!("Running {action}...")).await;
            let output = run_fix(action).await?;
            send(output).await;
        }
    }
    Ok(())
}

/// Whether Orca's VM runs but Linux in it has stayed silent for more than
/// three minutes (a normal boot takes under one): stuck early in boot.
async fn lima_boot_stuck(vm: &str) -> bool {
    let started = std::fs::metadata(orca_core::vm_boot::vm_dir(vm).join("ha.pid")).and_then(|m| m.modified());
    let booting_for = started.ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
    booting_for > std::time::Duration::from_secs(180) && !lima_guest_answers(vm).await
}

/// Whether Linux in the VM answers `limactl shell` within 20 seconds.
async fn lima_guest_answers(vm: &str) -> bool {
    let shell = Command::new("limactl")
        .env("PATH", extended_path())
        .args(["shell", "--workdir", "/", vm, "true"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(20), shell).await,
        Ok(Ok(o)) if o.status.success()
    )
}

/// e2fsck from Homebrew's e2fsprogs (macOS has none of its own).
#[cfg(target_os = "macos")]
fn find_e2fsck() -> Option<std::path::PathBuf> {
    [
        "/opt/homebrew/opt/e2fsprogs/sbin/e2fsck",
        "/usr/local/opt/e2fsprogs/sbin/e2fsck",
    ]
    .iter()
    .map(std::path::PathBuf::from)
    .find(|p| p.is_file())
}

/// Rescue: for a VM that doesn't boot. Stop it, keep an APFS clone of its
/// disk, check and repair every ext4 filesystem on it with e2fsck, start it,
/// and start the containers its abrupt stop killed. The clone is removed
/// once Docker answers, and kept (with a note) otherwise.
#[cfg(target_os = "macos")]
async fn rescue_lima_vm<F, Fut>(
    vm: &str,
    status: &str,
    send: &F,
    tx: &tokio::sync::mpsc::Sender<String>,
) -> anyhow::Result<()>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    use orca_core::vm_boot;
    let vm = vm.to_string();
    let Some(_guard) = vm_boot::RescueGuard::take() else {
        anyhow::bail!("A rescue is running already");
    };
    let _vm_lock = take_vm_saying(send).await;
    let Some(disk) = vm_boot::disk_path(&vm) else {
        anyhow::bail!("Can't find the disk of Lima VM '{vm}'");
    };
    send(format!(">>> Rescuing Orca's VM '{vm}' ({status})\n")).await;
    send("    Your containers, images and volumes stay: they're on the disk this checks.\n\n".into()).await;

    send(">>> Step 1/6: Getting e2fsck (Homebrew's e2fsprogs)\n".into()).await;
    let e2fsck = match find_e2fsck() {
        Some(p) => p,
        None => {
            run_cmd_streaming("brew", &["install", "e2fsprogs"], tx)
                .await
                .map_err(|e| anyhow::anyhow!("Installing e2fsprogs failed: {e}"))?;
            find_e2fsck().ok_or_else(|| anyhow::anyhow!("e2fsck isn't there after installing e2fsprogs"))?
        }
    };
    send(format!("    {}\n", e2fsck.display())).await;

    send(">>> Step 2/6: Stopping the VM\n".into()).await;
    let _ = run_cmd_timeout("limactl", &["stop", "--force", &vm], 60).await;
    // The disk must be closed before anything reads or writes it.
    let mut stopped = false;
    for _ in 0..30 {
        let status = run_cmd("limactl", &["list", "--format", "{{.Status}}", &vm])
            .await
            .unwrap_or_default();
        if status.trim() == "Stopped" {
            stopped = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    if !stopped {
        anyhow::bail!("The VM didn't stop, so its disk can't be checked safely");
    }
    send("    Stopped.\n".into()).await;

    send(">>> Step 3/6: Copying the disk first (an APFS clone: instant, no extra space)\n".into()).await;
    let backup = disk.with_file_name(format!(
        "{}.before-rescue",
        disk.file_name().and_then(|n| n.to_str()).unwrap_or("disk")
    ));
    let _ = std::fs::remove_file(&backup);
    let cloned = run_cmd("cp", &["-c", &disk.to_string_lossy(), &backup.to_string_lossy()])
        .await
        .is_ok();
    if cloned {
        send(format!("    {}\n", backup.display())).await;
    } else {
        send(
            "    Couldn't clone it (not on APFS?): going on without a copy, as Linux's own boot check would.\n".into(),
        )
        .await;
    }

    send(">>> Step 4/6: Checking and repairing its filesystems\n".into()).await;
    let parts = vm_boot::partitions(&disk).map_err(|e| anyhow::anyhow!("Reading the disk's partitions: {e}"))?;
    let ext4: Vec<_> = parts.iter().filter(|p| vm_boot::is_ext4(&disk, p.offset)).collect();
    if ext4.is_empty() {
        anyhow::bail!("No Linux filesystem found on {}", disk.display());
    }
    for part in ext4 {
        let label = if part.name.is_empty() {
            format!("partition {}", part.number)
        } else {
            part.name.clone()
        };
        send(format!("    {label}:\n")).await;
        let target = format!("{}?offset={}", disk.display(), part.offset);
        // 0: clean, 1 and 2: repaired, 4 and up: errors left or failed.
        let code = match run_cmd_streaming(&e2fsck.to_string_lossy(), &["-f", "-y", &target], tx).await {
            Ok(()) => 0,
            Err(e) => e.strip_prefix("exit code ").and_then(|c| c.parse().ok()).unwrap_or(8),
        };
        match code {
            0 => send(format!("    {label} is fine.\n")).await,
            1 | 2 => send(format!("    {label}: errors repaired.\n")).await,
            _ => {
                send(format!("\n    e2fsck couldn't repair {label} (exit code {code}).\n")).await;
                if cloned {
                    send(format!("    The disk as it was is kept at {}.\n", backup.display())).await;
                }
                send("    Use Ask Claude or Codex on System Health to look into it.\n".into()).await;
                anyhow::bail!("e2fsck couldn't repair {label}");
            }
        }
    }

    send(">>> Step 5/6: Starting the VM\n".into()).await;
    let started_at = chrono::Utc::now();
    if let Err(e) = run_cmd_streaming("limactl", &["start", "--timeout", "5m", &vm], tx).await {
        send(format!("\n    Start failed: {e}\n")).await;
        if let Some(console) = vm_boot::console_tail(&vm, 15).filter(|c| !c.trim().is_empty()) {
            send(format!("    The VM's console ends with:\n{console}\n")).await;
        }
        if cloned {
            send(format!("    The disk as it was is kept at {}.\n", backup.display())).await;
        }
        anyhow::bail!("The VM didn't start after the repair");
    }
    // So it doesn't stop at a prompt again: repair at boot, console Orca shows.
    let _ = run_cmd(
        "limactl",
        &["shell", &vm, "sudo", "sh", "-c", &vm_boot::boot_safety_script()],
    )
    .await;

    send(">>> Step 6/6: Waiting for Docker, then starting what was running\n".into()).await;
    let socket = vm_boot::vm_dir(&vm).join("sock/docker.sock");
    let socket = socket.to_string_lossy().to_string();
    let mut up = false;
    for _ in 0..30 {
        if engine_at(&socket).await.is_some() {
            up = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    if !up {
        send("    The VM is up but Docker in it doesn't answer yet. Click Diagnose in a minute.\n".into()).await;
        anyhow::bail!("Docker didn't answer after the rescue");
    }
    let restarted = start_killed_containers(&socket, started_at).await;
    send(format!(
        "    Docker answers. Started {restarted} container(s) the abrupt stop had killed.\n"
    ))
    .await;
    if cloned {
        let _ = std::fs::remove_file(&backup);
        send("    Removed the copy of the disk.\n".into()).await;
    }
    send("\nRescue complete.\n".into()).await;
    Ok(())
}

/// A client for the engine on the unix socket at `socket`, if one answers
/// there. Talks to the socket directly, so it doesn't need a `docker` CLI on
/// this computer, nor a context: after Docker Desktop is uninstalled there
/// may be neither, while Orca's engine runs fine.
async fn engine_at(socket: &str) -> Option<bollard::Docker> {
    #[cfg(unix)]
    {
        let path = socket.strip_prefix("unix://").unwrap_or(socket);
        if !std::path::Path::new(path).exists() {
            return None;
        }
        let docker = bollard::Docker::connect_with_socket(path, 10, bollard::API_DEFAULT_VERSION).ok()?;
        match tokio::time::timeout(std::time::Duration::from_secs(3), docker.ping()).await {
            Ok(Ok(_)) => Some(docker),
            _ => None,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = socket;
        None
    }
}

/// The server version of the engine on the unix socket at `socket`, if one
/// answers there (see [`engine_at`]).
async fn engine_version_at(socket: &str) -> Option<String> {
    let docker = engine_at(socket).await?;
    // `/info`, not `/version`: rootless dockerd before 29.9.1 leaks memory on
    // every `/version` (see `BollardRuntime::server_version`).
    let version = match tokio::time::timeout(std::time::Duration::from_secs(5), docker.info()).await {
        Ok(Ok(info)) => info.server_version.unwrap_or_default(),
        _ => String::new(),
    };
    // It answered `_ping`: it runs, even if it doesn't say its version.
    Some(if version.trim().is_empty() {
        "unknown".to_string()
    } else {
        version.trim().to_string()
    })
}

/// The IDs of the containers running on the engine at `socket`, or `None`
/// when it doesn't answer (so "none run" and "couldn't ask" differ).
#[cfg(target_os = "macos")]
async fn running_container_ids(socket: &str) -> Option<Vec<String>> {
    let docker = engine_at(socket).await?;
    let running = docker
        .list_containers(Some(bollard::container::ListContainersOptions::<String> {
            all: false,
            ..Default::default()
        }))
        .await
        .ok()?;
    Some(running.into_iter().filter_map(|c| c.id).collect())
}

/// Start the containers an abrupt VM stop killed: Docker marks those exited
/// with code 255 when it starts again, after `since`. Returns how many.
#[cfg(target_os = "macos")]
async fn start_killed_containers(socket: &str, since: chrono::DateTime<chrono::Utc>) -> usize {
    let Some(docker) = engine_at(socket).await else {
        return 0;
    };
    let options = bollard::container::ListContainersOptions::<String> {
        all: true,
        filters: std::collections::HashMap::from([("status".to_string(), vec!["exited".to_string()])]),
        ..Default::default()
    };
    let Ok(exited) = docker.list_containers(Some(options)).await else {
        return 0;
    };
    let mut started = 0;
    for id in exited.into_iter().filter_map(|c| c.id) {
        let Ok(inspect) = docker.inspect_container(&id, None).await else {
            continue;
        };
        let Some(state) = inspect.state else {
            continue;
        };
        if state.exit_code != Some(255) {
            continue;
        }
        let killed_now = state
            .finished_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|t| t >= since);
        if killed_now && docker.start_container::<String>(&id, None).await.is_ok() {
            started += 1;
        }
    }
    started
}

/// The `docker` command on this computer, looked for where the daemon's
/// compose and build runs look for it (`dev::ops::cli_path`): Homebrew's,
/// /usr/local/bin, Docker Desktop's and Rancher Desktop's user folders, PATH.
pub fn host_docker_cli() -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let mut dirs: Vec<String> = vec![
        "/opt/homebrew/bin".into(),
        "/usr/local/bin".into(),
        format!("{home}/.docker/bin"),
        format!("{home}/.rd/bin"),
    ];
    if let Ok(path) = std::env::var("PATH") {
        dirs.extend(path.split(':').map(String::from));
    }
    dirs.into_iter()
        .map(|d| std::path::Path::new(&d).join("docker"))
        // A link into an uninstalled Docker.app still exists as a link: follow it.
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file()))
        .map(|p| p.to_string_lossy().to_string())
}

/// Whether `path` leads into Docker Desktop's app: then it goes when Docker
/// Desktop is uninstalled, and Orca shouldn't depend on it.
fn from_docker_desktop(path: &std::path::Path) -> bool {
    std::fs::canonicalize(path).is_ok_and(|p| p.to_string_lossy().contains("/Docker.app/"))
}

/// What setup installs from Homebrew for the `docker` command: whatever is
/// missing, and whatever only Docker Desktop provides. Checking only that
/// `docker --version` works let a Mac with Docker Desktop keep Desktop's
/// command, which its uninstaller then takes away.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct DockerCliNeeds {
    cli: bool,
    compose: bool,
    buildx: bool,
}

impl DockerCliNeeds {
    /// The Homebrew formulae for what's needed.
    fn formulae(&self) -> Vec<&'static str> {
        [
            (self.cli, "docker"),
            (self.compose, "docker-compose"),
            (self.buildx, "docker-buildx"),
        ]
        .into_iter()
        .filter_map(|(needed, f)| needed.then_some(f))
        .collect()
    }

    /// The plugins to link into ~/.docker/cli-plugins.
    fn plugins(&self) -> Vec<&'static str> {
        [(self.compose, "docker-compose"), (self.buildx, "docker-buildx")]
            .into_iter()
            .filter_map(|(needed, p)| needed.then_some(p))
            .collect()
    }
}

/// Whether some `docker` command on this computer answers, Docker Desktop's
/// included.
async fn docker_cli_answers() -> bool {
    match host_docker_cli() {
        Some(cli) => run_cmd(&cli, &["--version"]).await.is_ok(),
        None => false,
    }
}

async fn docker_cli_needs() -> DockerCliNeeds {
    let all = DockerCliNeeds {
        cli: true,
        compose: true,
        buildx: true,
    };
    // Homebrew on Intel Macs links into /usr/local/bin, where Docker Desktop's
    // links are too, and installing over them fails: there only what's
    // missing counts, as before.
    let replace_desktop = run_cmd("brew", &["--prefix"])
        .await
        .is_ok_and(|p| p.trim() != "/usr/local");
    let cli = host_docker_cli().filter(|c| !(replace_desktop && from_docker_desktop(std::path::Path::new(c))));
    let Some(cli) = cli else {
        return all;
    };
    if run_cmd(&cli, &["--version"]).await.is_err() {
        return all;
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let plugin_needed = |sub: &'static str| {
        let cli = cli.clone();
        let home = home.clone();
        async move {
            let user = std::path::Path::new(&home).join(format!(".docker/cli-plugins/docker-{sub}"));
            let desktop = std::path::Path::new("/Applications/Docker.app/Contents/Resources/cli-plugins")
                .join(format!("docker-{sub}"));
            run_cmd(&cli, &[sub, "version"]).await.is_err()
                || (replace_desktop
                    && (from_docker_desktop(&user)
                        // No plugin of the user's own while Docker Desktop has
                        // one: it's most likely Desktop's that answers.
                        || (std::fs::symlink_metadata(&user).is_err() && desktop.exists())))
        }
    };
    DockerCliNeeds {
        cli: false,
        compose: plugin_needed("compose").await,
        buildx: plugin_needed("buildx").await,
    }
}

/// Link Homebrew's `plugins` (`docker-compose`, `docker-buildx`) into
/// ~/.docker/cli-plugins, replacing what's there: often a link into
/// Docker.app. Returns a line per plugin, for the log.
async fn link_brew_plugins(plugins: &[&str]) -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    let dir = format!("{home}/.docker/cli-plugins");
    let _ = std::fs::create_dir_all(&dir);
    let mut said = Vec::new();
    for plugin in plugins {
        let Ok(prefix) = run_cmd("brew", &["--prefix", plugin]).await else {
            said.push(format!("Couldn't find Homebrew's {plugin}"));
            continue;
        };
        let target = format!("{}/bin/{plugin}", prefix.trim());
        let link = format!("{dir}/{plugin}");
        // `brew --prefix` names the path even when the formula isn't installed
        // (its install failed, say): keep a link that works, such as Desktop's.
        if !std::path::Path::new(&target).exists() {
            said.push(format!("Homebrew's {plugin} isn't installed; left {link} as it is"));
            continue;
        }
        let _ = std::fs::remove_file(&link);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link);
        #[cfg(not(unix))]
        let linked: std::io::Result<()> = Err(std::io::Error::other("no symlinks here"));
        said.push(match linked {
            Ok(()) => format!("Linked {link}"),
            Err(e) => format!("Couldn't link {link}: {e}"),
        });
    }
    said
}

/// Point `cli`'s `lima-orca` context at the engine on `socket` and use it:
/// setup's last step, and the Docker CLI check's fix. Stale contexts from
/// older setups (`lima`, `lima-docker`) go.
async fn configure_lima_context(cli: &str, socket: &str) -> Result<(), String> {
    let _ = run_cmd(cli, &["context", "rm", "-f", "lima"]).await;
    let _ = run_cmd(cli, &["context", "rm", "-f", "lima-orca"]).await;
    let _ = run_cmd(cli, &["context", "rm", "-f", "lima-docker"]).await;
    run_cmd(
        cli,
        &[
            "context",
            "create",
            "lima-orca",
            "--description",
            "Orca Lima runtime",
            "--docker",
            &format!("host=unix://{socket}"),
        ],
    )
    .await?;
    run_cmd(cli, &["context", "use", "lima-orca"]).await.map(|_| ())
}

/// What's missing for the `docker` command on this Mac to work with Orca's
/// engine in VM `vm`: the command itself, its compose and buildx plugins, or
/// the `lima-orca` context on the VM's socket. `None` when nothing is.
#[cfg(target_os = "macos")]
async fn host_docker_cli_missing(vm: &str) -> Option<Vec<&'static str>> {
    let Some(cli) = host_docker_cli() else {
        return Some(vec!["the docker command"]);
    };
    let mut missing = Vec::new();
    if run_cmd(&cli, &["compose", "version"]).await.is_err() {
        missing.push("docker compose");
    }
    if run_cmd(&cli, &["buildx", "version"]).await.is_err() {
        missing.push("docker buildx");
    }
    let socket = orca_core::vm_boot::vm_dir(vm).join("sock/docker.sock");
    let want = format!("unix://{}", socket.display());
    let host = run_cmd(
        &cli,
        &[
            "context",
            "inspect",
            "lima-orca",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ],
    )
    .await;
    if host.as_deref().map(str::trim) != Ok(want.as_str()) {
        missing.push("the lima-orca context");
    }
    (!missing.is_empty()).then_some(missing)
}

/// System Health's "Docker CLI" check, when Orca's engine runs in VM `vm`:
/// only shown when something is missing.
#[cfg(target_os = "macos")]
async fn check_host_docker_cli(vm: &str) -> Option<HealthCheck> {
    let missing = host_docker_cli_missing(vm).await?;
    let no_cli = missing == ["the docker command"];
    Some(HealthCheck {
        name: "Docker CLI".to_string(),
        description: if no_cli {
            "Orca's engine runs, but there's no `docker` command on this Mac (Docker Desktop's \
             uninstaller removes its own). Compose stacks, builds and `docker` in Terminal need it."
                .to_string()
        } else {
            format!(
                "Orca's engine runs, but the `docker` command on this Mac is missing {}.",
                missing.join(", ")
            )
        },
        status: CheckStatus::Warning,
        fix_action: Some("setup_docker_cli".to_string()),
        details: Some(
            "Installs docker, docker-compose and docker-buildx with Homebrew where missing, and \
             points the `lima-orca` context at Orca's engine. The VM, containers and images are \
             not touched."
                .to_string(),
        ),
    })
}

/// Helpers for repair_lima_orca. Mirror the daemon-side logic in
/// `orca-daemon/src/main.rs` but stream progress through the SSE channel
/// so the GUI's repair dialog can show the user what's happening.
#[cfg(target_os = "macos")]
async fn find_lima_vm_for_repair() -> Option<(String, String)> {
    let out = run_cmd("limactl", &["list", "--format", "{{.Name}}\t{{.Status}}"])
        .await
        .ok()?;
    let mut orca = None;
    let mut docker = None;
    for line in out.lines() {
        let mut it = line.split('\t');
        let name = it.next().unwrap_or("").trim();
        let status = it.next().unwrap_or("").trim().to_string();
        match name {
            "orca" => orca = Some(("orca".to_string(), status)),
            "docker" => docker = Some(("docker".to_string(), status)),
            _ => {}
        }
    }
    orca.or(docker)
}

/// Orca's VM for System Health, saying so when it waits: the daemon's own
/// recovery lets go at once, another repair or rescue only when it's done.
#[cfg(target_os = "macos")]
async fn take_vm_saying<F, Fut>(send: &F) -> orca_core::vm_boot::VmLock
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    use orca_core::vm_boot;
    if let Some(lock) = vm_boot::try_lock_vm() {
        return lock;
    }
    send("    Orca is starting or repairing the VM already: waiting for that to stop.\n".into()).await;
    let lock = vm_boot::take_vm().await;
    send("    Done waiting.\n\n".into()).await;
    lock
}

/// Stop the VM: properly for up to a minute, then by force. A plain
/// `limactl stop` waits forever when the VM's host agent is gone but Lima
/// still thinks it runs, which is what Repair is for.
#[cfg(target_os = "macos")]
async fn stop_lima_vm(vm: &str) -> Result<(), String> {
    // Graceful first: `--force` alone leaves the VM in a bad state when it's
    // already stopped.
    let _ = run_cmd_timeout("limactl", &["stop", vm], 60).await;
    run_cmd_timeout("limactl", &["stop", "--force", vm], 60)
        .await
        .map(|_| ())
}

#[cfg(target_os = "macos")]
async fn lima_repair_clean<F, Fut>(vm: &str, send: &F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = format!("{home}/.lima/{vm}");

    let sock_dir = format!("{dir}/sock");
    if std::path::Path::new(&sock_dir).exists() {
        match std::fs::remove_dir_all(&sock_dir) {
            Ok(_) => send("    Removed sock/ directory\n".into()).await,
            Err(e) => send(format!("    Could not remove sock/: {e}\n")).await,
        }
    }

    // Match the ephemerals list in orca-daemon/src/main.rs::lima_deep_clean.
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
    let mut removed = 0;
    for name in &ephemerals {
        let p = format!("{dir}/{name}");
        if std::path::Path::new(&p).exists() && std::fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    send(format!("    Removed {removed} ephemeral state file(s)\n")).await;
}

/// Decode command output, handling UTF-16LE (common from Windows CLI tools like wsl.exe).
fn decode_output(bytes: &[u8]) -> String {
    // Check for UTF-16LE BOM (FF FE) or null bytes interleaved with ASCII
    // which is the telltale sign of UTF-16LE without BOM
    let is_utf16 = (bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE)
        || (bytes.len() >= 4 && bytes[1] == 0 && bytes[3] == 0);

    if is_utf16 {
        let skip = if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
            2
        } else {
            0
        };
        let u16s: Vec<u16> = bytes[skip..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(bytes).to_string()
    }
}

async fn check_docker_installed() -> HealthCheck {
    // Try via PATH (which we extend), then explicit common paths as fallback
    let result = match run_cmd("docker", &["--version"]).await {
        Ok(v) => Ok(v),
        Err(_) => match run_cmd("/usr/local/bin/docker", &["--version"]).await {
            Ok(v) => Ok(v),
            Err(_) => run_cmd("/opt/homebrew/bin/docker", &["--version"]).await,
        },
    };

    // On Windows, also check inside WSL if the host check failed
    #[cfg(target_os = "windows")]
    let result = match result {
        Ok(v) => Ok(v),
        Err(_) => run_cmd("wsl", &["docker", "--version"]).await,
    };

    match result {
        Ok(version) => HealthCheck {
            name: "Docker Runtime".to_string(),
            description: "Container runtime is available".to_string(),
            status: CheckStatus::Pass,
            fix_action: None,
            details: Some(version),
        },
        Err(e) => HealthCheck {
            name: "Docker Runtime".to_string(),
            description: "No container runtime found".to_string(),
            status: CheckStatus::Fail,
            fix_action: Some(if cfg!(target_os = "linux") {
                "install_docker_linux".to_string()
            } else if cfg!(target_os = "macos") {
                "setup_docker_macos".to_string()
            } else {
                "install_docker".to_string()
            }),
            details: Some(format!("Docker/Podman not in PATH: {e}")),
        },
    }
}

async fn check_podman_installed() -> HealthCheck {
    match run_cmd("podman", &["--version"]).await {
        Ok(version) => HealthCheck {
            name: "Podman Runtime".to_string(),
            description: "Podman CLI is installed".to_string(),
            status: CheckStatus::Pass,
            fix_action: None,
            details: Some(version),
        },
        Err(e) => HealthCheck {
            name: "Podman Runtime".to_string(),
            description: "Podman CLI is installed (alternative to Docker)".to_string(),
            status: CheckStatus::Warning,
            fix_action: Some("install_podman_linux".to_string()),
            details: Some(format!("Not found: {e}")),
        },
    }
}

async fn check_docker_socket() -> HealthCheck {
    let sock = std::path::Path::new("/var/run/docker.sock");
    if sock.exists() {
        HealthCheck {
            name: "Docker Socket".to_string(),
            description: "Docker daemon socket exists at /var/run/docker.sock".to_string(),
            status: CheckStatus::Pass,
            fix_action: None,
            details: Some("/var/run/docker.sock".to_string()),
        }
    } else {
        HealthCheck {
            name: "Docker Socket".to_string(),
            description: "Docker daemon socket at /var/run/docker.sock".to_string(),
            status: CheckStatus::Fail,
            fix_action: Some("start_docker".to_string()),
            details: Some("Socket not found — Docker daemon may not be running".to_string()),
        }
    }
}

async fn check_docker_running() -> HealthCheck {
    let cli = detect_cli().await;
    match run_cmd(cli, &["info", "--format", "{{.ServerVersion}}"]).await {
        Ok(version) => HealthCheck {
            name: "Container Daemon".to_string(),
            description: format!("{cli} daemon is running and responsive"),
            status: CheckStatus::Pass,
            fix_action: None,
            details: Some(format!("Server version: {version}")),
        },
        Err(e) => {
            let fix = if cli == "podman" {
                "start_podman".to_string()
            } else {
                "start_docker".to_string()
            };
            HealthCheck {
                name: "Container Daemon".to_string(),
                description: format!("{cli} daemon is running and responsive"),
                status: CheckStatus::Fail,
                fix_action: Some(fix),
                details: Some(format!("Daemon not responding: {e}")),
            }
        }
    }
}

async fn check_docker_group() -> HealthCheck {
    // Check if current user is in the docker group
    match run_cmd("id", &["-nG"]).await {
        Ok(groups) => {
            let in_group = groups.split_whitespace().any(|g| g == "docker");
            if in_group {
                HealthCheck {
                    name: "Docker Group".to_string(),
                    description: "Current user is in the docker group".to_string(),
                    status: CheckStatus::Pass,
                    fix_action: None,
                    details: Some("User is in the docker group".to_string()),
                }
            } else {
                // Check if running as root (root doesn't need docker group)
                let is_root = std::env::var("USER").map(|u| u == "root").unwrap_or(false);
                if is_root {
                    HealthCheck {
                        name: "Docker Group".to_string(),
                        description: "Current user is in the docker group".to_string(),
                        status: CheckStatus::Pass,
                        fix_action: None,
                        details: Some("Running as root (group membership not needed)".to_string()),
                    }
                } else {
                    HealthCheck {
                        name: "Docker Group".to_string(),
                        description: "Current user is in the docker group (required for rootless Docker)".to_string(),
                        status: CheckStatus::Warning,
                        fix_action: Some("add_docker_group".to_string()),
                        details: Some("User is not in the docker group — you may need to use sudo".to_string()),
                    }
                }
            }
        }
        Err(e) => HealthCheck {
            name: "Docker Group".to_string(),
            description: "Current user is in the docker group".to_string(),
            status: CheckStatus::Warning,
            fix_action: None,
            details: Some(format!("Could not check groups: {e}")),
        },
    }
}

async fn check_wsl2_enabled() -> HealthCheck {
    match run_cmd("wsl", &["--status"]).await {
        Ok(output) => {
            let has_wsl2 = output.contains("2") || output.to_lowercase().contains("wsl 2");
            if has_wsl2 {
                HealthCheck {
                    name: "WSL2".to_string(),
                    description: "Windows Subsystem for Linux 2 is enabled".to_string(),
                    status: CheckStatus::Pass,
                    fix_action: None,
                    details: Some(output.lines().next().unwrap_or(&output).to_string()),
                }
            } else {
                HealthCheck {
                    name: "WSL2".to_string(),
                    description: "Windows Subsystem for Linux 2 is required for containers".to_string(),
                    status: CheckStatus::Fail,
                    fix_action: Some("enable_wsl2".to_string()),
                    details: Some("WSL2 does not appear to be active".to_string()),
                }
            }
        }
        Err(e) => HealthCheck {
            name: "WSL2".to_string(),
            description: "Windows Subsystem for Linux 2 is required for containers".to_string(),
            status: CheckStatus::Fail,
            fix_action: Some("enable_wsl2".to_string()),
            details: Some(format!("WSL not available: {e}")),
        },
    }
}

// --- Leaving Docker Desktop (macOS only) ---

/// Switch Docker CLI to use the Orca Lima runtime context.
#[cfg(target_os = "macos")]
pub async fn switch_to_orca_runtime() -> anyhow::Result<String> {
    // 1. Check that the Orca Lima VM exists
    let home = std::env::var("HOME").map_err(|_| anyhow::anyhow!("HOME not set"))?;
    let socket = format!("{home}/.lima/orca/sock/docker.sock");

    if !std::path::Path::new(&socket).exists() {
        return Err(anyhow::anyhow!(
            "Orca Lima VM not found. Please set up Docker via the System Health page first."
        ));
    }

    // 2. Ensure the lima-orca Docker context exists, create it if missing
    let context_exists = run_cmd("docker", &["context", "inspect", "lima-orca"]).await.is_ok();

    if !context_exists {
        let host = format!("unix://{socket}");
        run_cmd(
            "docker",
            &[
                "context",
                "create",
                "lima-orca",
                "--docker",
                &format!("host={host}"),
                "--description",
                "Orca Lima runtime",
            ],
        )
        .await
        .map_err(|e| anyhow::anyhow!("Failed to create Docker context: {e}"))?;
    }

    // 3. Switch to the lima-orca context
    run_cmd("docker", &["context", "use", "lima-orca"])
        .await
        .map_err(|e| anyhow::anyhow!("Failed to switch Docker context: {e}"))?;

    // 4. Verify connectivity
    match run_cmd("docker", &["info", "--format", "{{.ServerVersion}}"]).await {
        Ok(version) => Ok(format!(
            "Switched to Orca runtime (Docker {}). The Docker CLI now uses the lightweight Lima VM.",
            version.trim()
        )),
        Err(_) => Ok("Switched Docker context to lima-orca. The runtime may still be starting up.".to_string()),
    }
}

#[cfg(not(target_os = "macos"))]
pub async fn switch_to_orca_runtime() -> anyhow::Result<String> {
    Err(anyhow::anyhow!("Runtime switching is only supported on macOS"))
}

/// Stop Docker Desktop application (macOS only).
#[cfg(target_os = "macos")]
pub async fn stop_docker_desktop() -> anyhow::Result<()> {
    // Try osascript first (graceful quit)
    let result = run_cmd("osascript", &["-e", "quit app \"Docker\""]).await;
    if result.is_ok() {
        return Ok(());
    }

    // Fallback: killall
    let _ = run_cmd("killall", &["Docker Desktop"]).await;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub async fn stop_docker_desktop() -> anyhow::Result<()> {
    Err(anyhow::anyhow!("Stopping Docker Desktop is only supported on macOS"))
}

/// Orca's engine on Windows: its WSL distro, and Docker in it answering.
#[cfg(target_os = "windows")]
async fn check_wsl_engine() -> HealthCheck {
    use crate::wsl;
    if !wsl::exists().await {
        return HealthCheck {
            name: "Docker Runtime".to_string(),
            description: format!(
                "Orca runs Docker in a WSL distro of its own, {}, made from Ubuntu {}. Click Fix to set it up \
                 (a few minutes). Your own distros aren't changed.",
                wsl::DISTRO,
                wsl::UBUNTU_RELEASE
            ),
            status: CheckStatus::Fail,
            fix_action: Some("setup_wsl_engine".to_string()),
            details: None,
        };
    }
    let answering = match wsl::client(10) {
        Ok(d) => d.ping().await.is_ok(),
        Err(_) => false,
    };
    if answering {
        HealthCheck {
            name: "Docker Runtime".to_string(),
            description: format!("Docker is running in Orca's WSL distro, {}", wsl::DISTRO),
            status: CheckStatus::Pass,
            fix_action: None,
            details: Some(wsl::address()),
        }
    } else {
        HealthCheck {
            name: "Docker Runtime".to_string(),
            description: format!(
                "Orca's WSL distro, {}, is there but Docker in it isn't answering. Click Fix to repair it \
                 (images and volumes are kept).",
                wsl::DISTRO
            ),
            status: CheckStatus::Fail,
            fix_action: Some("repair_wsl_engine".to_string()),
            details: None,
        }
    }
}

#[cfg(not(target_os = "windows"))]
async fn check_wsl_engine() -> HealthCheck {
    unreachable!("Windows only")
}

async fn check_podman_socket() -> HealthCheck {
    // Check rootless socket first, then root socket
    let uid = std::env::var("UID")
        .or_else(|_| std::fs::read_to_string("/proc/self/loginuid").map(|s| s.trim().to_string()))
        .unwrap_or_default();

    let rootless = format!("/run/user/{uid}/podman/podman.sock");
    let root = "/run/podman/podman.sock";

    let (found, path) = if std::path::Path::new(&rootless).exists() {
        (true, rootless)
    } else if std::path::Path::new(root).exists() {
        (true, root.to_string())
    } else {
        (false, String::new())
    };

    if found {
        HealthCheck {
            name: "Podman Socket".to_string(),
            description: "Podman API socket is available".to_string(),
            status: CheckStatus::Pass,
            fix_action: None,
            details: Some(path),
        }
    } else {
        HealthCheck {
            name: "Podman Socket".to_string(),
            description: "Podman API socket for container management".to_string(),
            status: CheckStatus::Warning,
            fix_action: Some("start_podman".to_string()),
            details: Some("Podman socket not found — try: systemctl --user start podman.socket".to_string()),
        }
    }
}

async fn check_nvidia_gpu() -> HealthCheck {
    // Check for NVIDIA GPU
    let has_gpu = if cfg!(target_os = "windows") {
        // On Windows, check inside WSL
        run_cmd(
            "wsl",
            &[
                "-d",
                "orca",
                "-u",
                "root",
                "--exec",
                "nvidia-smi",
                "--query-gpu=name",
                "--format=csv,noheader",
            ],
        )
        .await
    } else {
        run_cmd("nvidia-smi", &["--query-gpu=name", "--format=csv,noheader"]).await
    };

    match has_gpu {
        Ok(gpu_name) => {
            let gpu = gpu_name.trim().lines().next().unwrap_or("").to_string();
            // Check for NVIDIA Container Toolkit
            let toolkit = if cfg!(target_os = "windows") {
                run_cmd(
                    "wsl",
                    &[
                        "-d",
                        "orca",
                        "-u",
                        "root",
                        "--exec",
                        "nvidia-container-cli",
                        "--version",
                    ],
                )
                .await
            } else {
                run_cmd("nvidia-container-cli", &["--version"]).await
            };

            match toolkit {
                Ok(ver) => HealthCheck {
                    name: "NVIDIA GPU".to_string(),
                    description: "GPU acceleration available for AI workloads".to_string(),
                    status: CheckStatus::Pass,
                    fix_action: None,
                    details: Some(format!(
                        "{} — Container Toolkit {}",
                        gpu,
                        ver.trim().lines().next().unwrap_or("")
                    )),
                },
                Err(_) => HealthCheck {
                    name: "NVIDIA GPU".to_string(),
                    description: format!("{} detected but Container Toolkit not installed", gpu),
                    status: CheckStatus::Warning,
                    fix_action: Some("install_nvidia_toolkit".to_string()),
                    details: Some(format!(
                        "{} — install nvidia-container-toolkit for GPU in containers",
                        gpu
                    )),
                },
            }
        }
        Err(_) => HealthCheck {
            name: "NVIDIA GPU".to_string(),
            description: "No NVIDIA GPU detected — optional, only needed for local AI acceleration".to_string(),
            status: CheckStatus::Pass,
            fix_action: None,
            details: None,
        },
    }
}

/// Run all environment checks for the current platform. On macOS
/// `other_engine` is the socket of an engine picked instead of Orca's VM;
/// either way Docker Desktop's engine doesn't count, as Orca never uses it.
/// What the Docker Runtime check says about Orca's Lima VM when its Docker
/// doesn't answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimaDown {
    /// Orca is starting the VM, or a boot is underway: wait, nothing to fix.
    Starting,
    /// An old base that's unreachable: Repair restarts the same base.
    Recreate,
    /// Running, but Linux in it stopped at a boot prompt.
    Rescue,
    Repair,
}

/// Classify a Lima VM whose Docker doesn't answer. `status` is what
/// `limactl list` says; Lima reports "Broken" for a VM whose host agent it
/// can't reach yet, which is also how a VM looks while it boots after a Mac
/// restart. So while the daemon is still starting the engine
/// (`engine_starting`), or a host agent runs for a VM that isn't Running
/// yet (`host_agent`), the VM is starting, not broken: a boot stuck at a
/// prompt is the one exception.
pub fn classify_lima_down(
    status: &str,
    engine_starting: bool,
    host_agent: bool,
    stale_base: bool,
    boot_stuck: bool,
) -> LimaDown {
    let stuck = status == "Running" && boot_stuck;
    if engine_starting && !stuck {
        return LimaDown::Starting;
    }
    if stale_base {
        return LimaDown::Recreate;
    }
    if stuck {
        return LimaDown::Rescue;
    }
    if host_agent && status != "Running" {
        return LimaDown::Starting;
    }
    LimaDown::Repair
}

/// A boot that began in the last five minutes and whose host agent still
/// runs. Older than that, a host agent with no running VM is stuck, and
/// Repair is the answer.
fn boot_underway(vm: &str) -> bool {
    let recent = std::fs::metadata(orca_core::vm_boot::vm_dir(vm).join("ha.pid"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < std::time::Duration::from_secs(300));
    recent && orca_core::vm_boot::host_agent_running(vm)
}

/// The environment checks. `engine_starting`: the daemon is still bringing
/// its engine up (after a restart, its VM can take minutes), so a VM that
/// doesn't answer yet is starting rather than broken.
pub async fn check_environment(other_engine: Option<&str>, engine_starting: bool) -> EnvironmentStatus {
    let platform = detect_platform();
    let mut checks = Vec::new();

    match platform.as_str() {
        "linux" => {
            let docker = check_docker_installed().await;
            let docker_ok = docker.status == CheckStatus::Pass;
            checks.push(docker);
            checks.push(check_docker_socket().await);
            checks.push(check_docker_running().await);
            checks.push(check_docker_group().await);
            // Only show Podman checks if Docker is not installed (it's an alternative, not required alongside Docker)
            if !docker_ok {
                checks.push(check_podman_installed().await);
                checks.push(check_podman_socket().await);
            }
            let gpu = check_nvidia_gpu().await;
            if gpu.details.is_some() {
                checks.push(gpu);
            }
        }
        "macos" => {
            if let Some(sock) = other_engine {
                checks.push(match engine_version_at(sock).await {
                    Some(version) => HealthCheck {
                        name: "Docker Runtime".to_string(),
                        description: "The engine picked in Settings is running".to_string(),
                        status: CheckStatus::Pass,
                        fix_action: None,
                        details: Some(format!("Server version: {version} at {sock}")),
                    },
                    None => HealthCheck {
                        name: "Docker Runtime".to_string(),
                        description: format!(
                            "The engine picked in Settings isn't answering at {sock}. Start it, \
                                 or switch to Orca's engine in Settings."
                        ),
                        status: CheckStatus::Fail,
                        fix_action: None,
                        details: None,
                    },
                });
                return finish_environment(platform.clone(), checks);
            }
            // Orca's own VM: the CLI's context may point at Docker Desktop,
            // whose engine Orca doesn't use, so ask the VM's socket.
            let mut docker_running = None;
            if let Ok(home) = std::env::var("HOME") {
                for vm in &["orca", "docker"] {
                    let socket = format!("{home}/.lima/{vm}/sock/docker.sock");
                    if let Some(version) = engine_version_at(&socket).await {
                        docker_running = Some(version);
                        break;
                    }
                }
            }

            // Is there an Orca-managed Lima VM on an outdated base? Read from the
            // host-side generation marker, so this works even when the VM is
            // unreachable. Drives both the "Docker works but upgrade available"
            // nudge and the choice of Repair-vs-Recreate when Docker is down.
            let stale_base_vm = run_cmd("limactl", &["list", "--format", "{{.Name}}"])
                .await
                .ok()
                .and_then(|out| {
                    out.lines()
                        .map(|l| l.trim().to_string())
                        .find(|n| n == "orca" || n == "docker")
                })
                .filter(|vm| lima_vm_generation(vm) < ORCA_VM_GENERATION);

            if let Some(version) = docker_running {
                // Docker is running (via Docker Desktop, Lima, Colima, etc.)
                checks.push(HealthCheck {
                    name: "Docker Runtime".to_string(),
                    description: "Docker engine is running".to_string(),
                    status: CheckStatus::Pass,
                    fix_action: None,
                    details: Some(format!("Server version: {version}")),
                });
                // Docker works, but on an old base. Offer (don't force) an
                // upgrade — a happy user can ignore it; a user who's about to hit
                // a VPN rollout gets a one-click path onto the vsock base.
                if let Some(vm) = &stale_base_vm {
                    checks.push(HealthCheck {
                        name: "Docker VM Base".to_string(),
                        description: "Your Docker VM runs an older base (pre-Ubuntu 26.04, no vsock). \
                             Upgrading gives VPN-immune networking and drops the legacy kernel \
                             workaround. Optional — safe to skip if Docker works for you."
                            .to_string(),
                        status: CheckStatus::Warning,
                        fix_action: Some("recreate_lima_orca".to_string()),
                        details: Some(format!(
                            "Rebuilds VM '{vm}' on Ubuntu 26.04 + vsock SSH. Containers, images, \
                             and volumes inside it are NOT preserved — you'll re-pull/re-run them."
                        )),
                    });
                }
                // Only Orca's Lima VM on macOS has a fix (an in-VM apt update).
                #[cfg(target_os = "macos")]
                {
                    if let Some((vm, _)) = find_lima_vm_for_repair().await
                        && let Some(engine) = lima_engine_needing_update(&vm).await
                    {
                        let (a, b, c) = ROOTLESS_LEAK_FIXED_IN;
                        checks.push(HealthCheck {
                            name: "Docker Engine Update".to_string(),
                            description: format!(
                                "Docker Engine {engine} in the Docker VM leaks memory until the VM \
                                 runs out and Docker is killed (fixed in {a}.{b}.{c}). Update to the \
                                 latest Docker Engine."
                            ),
                            status: CheckStatus::Warning,
                            fix_action: Some("update_docker_engine".to_string()),
                            details: Some(format!(
                                "Updates Docker inside VM '{vm}' and restarts it. Running containers \
                                 stop for a moment and are started again; containers, images and \
                                 volumes are kept."
                            )),
                        });
                    }
                    // The engine runs, but the `docker` command on this Mac may be
                    // gone (Docker Desktop's uninstaller takes its own along), and
                    // Orca runs it for compose stacks and builds.
                    if let Some((vm, _)) = find_lima_vm_for_repair().await
                        && let Some(check) = check_host_docker_cli(&vm).await
                    {
                        checks.push(check);
                    }
                }
            } else {
                // Distinguish "Lima VM exists but not running" (offer Repair)
                // from "no VM at all" (offer Setup). Without this branch
                // both cases land on setup_docker_macos which is wrong for
                // an existing-but-stuck VM: it would refuse to recreate.
                let lima_vm_status = run_cmd("limactl", &["list", "--format", "{{.Name}}\t{{.Status}}"])
                    .await
                    .ok()
                    .and_then(|out| {
                        out.lines()
                            .filter_map(|line| {
                                let mut it = line.split('\t');
                                let name = it.next()?.trim();
                                let status = it.next()?.trim().to_string();
                                if name == "orca" || name == "docker" {
                                    Some((name.to_string(), status))
                                } else {
                                    None
                                }
                            })
                            .next()
                    });

                if let Some((vm, status)) = lima_vm_status {
                    let boot_stuck = status == "Running" && stale_base_vm.is_none() && lima_boot_stuck(&vm).await;
                    let kind = classify_lima_down(
                        &status,
                        engine_starting,
                        boot_underway(&vm),
                        stale_base_vm.is_some(),
                        boot_stuck,
                    );
                    if kind == LimaDown::Starting {
                        checks.push(HealthCheck {
                            name: "Docker Runtime".to_string(),
                            description: format!(
                                "Orca's VM '{vm}' is starting. After a restart it can take a few \
                                 minutes; Orca connects by itself when Docker answers."
                            ),
                            status: CheckStatus::Warning,
                            fix_action: None,
                            details: Some(format!("Lima reports the VM as {status} while it boots.")),
                        });
                    } else if kind == LimaDown::Recreate {
                        // An old-base VM that's unreachable is the NetBird case:
                        // Repair just restarts the same broken base and won't help.
                        // Steer straight to Recreate (which rebuilds on 26.04+vsock).
                        checks.push(HealthCheck {
                            name: "Docker Runtime".to_string(),
                            description: format!(
                                "Lima VM '{vm}' is {status} but Docker is unreachable, and it runs \
                                 an older base (pre-26.04, no vsock) that can fail behind a VPN. \
                                 Recreate to rebuild it on Ubuntu 26.04 + vsock."
                            ),
                            status: CheckStatus::Fail,
                            fix_action: Some("recreate_lima_orca".to_string()),
                            details: Some(
                                "Rebuilds the VM on the current base. Containers, images, and \
                                 volumes inside it are NOT preserved. (A plain Repair restarts the \
                                 same old base and usually won't fix a VPN-blocked VM.)"
                                    .to_string(),
                            ),
                        });
                    } else if kind == LimaDown::Rescue {
                        // Restarting won't help a VM that stops at the same
                        // prompt on every boot: Rescue checks its disk.
                        let console = orca_core::vm_boot::console_tail(&vm, 12).unwrap_or_default();
                        checks.push(HealthCheck {
                            name: "Docker Runtime".to_string(),
                            description: format!(
                                "Orca's VM '{vm}' runs but Linux in it hasn't started. It's usually \
                                 waiting for a disk check after its disk had errors. Click Rescue to \
                                 check and repair its disk (your containers and images stay)."
                            ),
                            status: CheckStatus::Fail,
                            fix_action: Some("rescue_lima_orca".to_string()),
                            details: Some(if console.trim().is_empty() {
                                "Stops the VM, copies its disk (instantly, no extra space), checks and \
                                 repairs its filesystems, starts it again and starts the containers that \
                                 were running. Its console shows nothing yet."
                                    .to_string()
                            } else {
                                format!("The VM's console ends with:\n{console}")
                            }),
                        });
                    } else {
                        checks.push(HealthCheck {
                            name: "Docker Runtime".to_string(),
                            description: format!(
                                "Lima VM '{vm}' is {status} — Docker is unreachable. \
                                 Click Repair to recover (preserves your containers and images)."
                            ),
                            status: CheckStatus::Fail,
                            fix_action: Some("repair_lima_orca".to_string()),
                            details: Some(
                                "Stops the VM, removes stale lock and socket files, and restarts it. \
                                 If repair fails, use the 'Recreate VM' button on the System Health page."
                                    .to_string(),
                            ),
                        });
                    }
                } else {
                    // No Lima VM yet — first-time setup.
                    checks.push(HealthCheck {
                        name: "Docker Runtime".to_string(),
                        description: "Docker is not running. Click Fix to install and configure automatically."
                            .to_string(),
                        status: CheckStatus::Fail,
                        fix_action: Some("setup_docker_macos".to_string()),
                        details: Some(
                            "Installs Homebrew, Lima, and Docker in a lightweight Linux VM using Apple Virtualization"
                                .to_string(),
                        ),
                    });
                }
            }
        }
        "windows" => {
            let wsl = check_wsl2_enabled().await;
            let wsl_ok = wsl.status == CheckStatus::Pass;
            checks.push(wsl);
            if wsl_ok {
                checks.push(check_wsl_engine().await);
            }
            // GPU check
            let gpu = check_nvidia_gpu().await;
            if gpu.details.is_some() {
                checks.push(gpu);
            }
        }
        _ => {}
    }

    finish_environment(platform, checks)
}

/// The status from the checks: ready when a container runtime is.
fn finish_environment(platform: String, checks: Vec<HealthCheck>) -> EnvironmentStatus {
    // Environment is ready if a container runtime is available
    // Docker Desktop counts only if it's actually installed (has details)
    let ready = checks
        .iter()
        .any(|c| c.name.contains("Runtime") && c.status == CheckStatus::Pass);

    let suggested = if checks
        .iter()
        .any(|c| c.name == "Podman Runtime" && c.status == CheckStatus::Pass)
    {
        "podman"
    } else {
        "docker"
    };

    EnvironmentStatus {
        ready,
        platform,
        checks,
        suggested_runtime: suggested.to_string(),
    }
}

/// Run an automated fix action.
pub async fn run_fix(action: &str) -> anyhow::Result<String> {
    tracing::info!("run_fix (non-streaming): action={action}");
    match action {
        "install_podman_linux" => {
            // Detect package manager and install
            if run_cmd("apt", &["--version"]).await.is_ok() {
                let output = run_cmd("sudo", &["apt", "install", "-y", "podman"])
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to install Podman via apt.\n\n\
                             You can try installing manually by running:\n\
                             sudo apt install -y podman\n\n\
                             Error: {e}"
                        )
                    })?;
                Ok(format!("Installed podman via apt:\n{output}"))
            } else if run_cmd("dnf", &["--version"]).await.is_ok() {
                let output = run_cmd("sudo", &["dnf", "install", "-y", "podman"])
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to install Podman via dnf.\n\n\
                             You can try installing manually by running:\n\
                             sudo dnf install -y podman\n\n\
                             Error: {e}"
                        )
                    })?;
                Ok(format!("Installed podman via dnf:\n{output}"))
            } else if run_cmd("pacman", &["--version"]).await.is_ok() {
                let output = run_cmd("sudo", &["pacman", "-S", "--noconfirm", "podman"])
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "Failed to install Podman via pacman.\n\n\
                             You can try installing manually by running:\n\
                             sudo pacman -S podman\n\n\
                             Error: {e}"
                        )
                    })?;
                Ok(format!("Installed podman via pacman:\n{output}"))
            } else {
                anyhow::bail!(
                    "Could not detect a supported package manager.\n\n\
                     Please install Podman manually for your distribution.\n\
                     See: https://podman.io/docs/installation#linux-distributions"
                )
            }
        }
        "install_docker_linux" => {
            let output = run_cmd("sh", &["-c", "curl -fsSL https://get.docker.com | sh"])
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "The Docker install script failed.\n\n\
                     You can try installing manually by running:\n\
                     curl -fsSL https://get.docker.com | sh\n\n\
                     Or see: https://docs.docker.com/engine/install/\n\n\
                     Error: {e}"
                    )
                })?;
            Ok(format!("Docker installed:\n{output}"))
        }
        "start_docker" => {
            #[cfg(target_os = "windows")]
            {
                // Orca's WSL distro: start it, and Docker in it.
                crate::wsl::connect(30)
                    .await
                    .ok_or_else(|| anyhow::anyhow!("Orca's engine didn't start. Use Repair on System Health."))?;
                Ok("Orca's engine is running.".to_string())
            }
            #[cfg(target_os = "macos")]
            {
                // Docker runs in Orca's Lima VM: restart the VM.
                let (vm, _) = find_lima_vm_for_repair()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("There is no Docker VM yet. Use Set up Docker first."))?;
                let _vm_lock = orca_core::vm_boot::take_vm().await;
                let _ = stop_lima_vm(&vm).await;
                run_cmd("limactl", &["start", "--timeout", "5m", &vm])
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "The Docker VM '{vm}' did not start again.\n\nTry Repair on this page.\n\nError: {e}"
                        )
                    })?;
                Ok(format!("Docker VM '{vm}' restarted."))
            }
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            {
                let output = run_cmd("sudo", &["systemctl", "start", "docker"]).await.map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to start the Docker daemon.\n\n\
                         Try running manually:\n\
                         sudo systemctl start docker\n\n\
                         If Docker is not installed, use the Install button above first.\n\n\
                         Error: {e}"
                    )
                })?;
                Ok(format!(
                    "Docker daemon started.{}",
                    if output.is_empty() {
                        String::new()
                    } else {
                        format!("\n{output}")
                    }
                ))
            }
        }
        "start_podman" => {
            // Try rootless socket first, fall back to root
            let output = run_cmd("systemctl", &["--user", "start", "podman.socket"]).await;
            match output {
                Ok(out) => Ok(format!(
                    "Podman socket started (rootless).{}",
                    if out.is_empty() {
                        String::new()
                    } else {
                        format!("\n{out}")
                    }
                )),
                Err(_) => {
                    let out = run_cmd("sudo", &["systemctl", "start", "podman.socket"])
                        .await
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "Failed to start the Podman socket.\n\n\
                             Try running manually:\n\
                             systemctl --user start podman.socket\n\
                             or: sudo systemctl start podman.socket\n\n\
                             If Podman is not installed, use the Install button above first.\n\n\
                             Error: {e}"
                            )
                        })?;
                    Ok(format!(
                        "Podman socket started (root).{}",
                        if out.is_empty() {
                            String::new()
                        } else {
                            format!("\n{out}")
                        }
                    ))
                }
            }
        }
        "add_docker_group" => {
            let user = std::env::var("USER").unwrap_or_else(|_| "unknown".to_string());
            let output = run_cmd("sudo", &["usermod", "-aG", "docker", &user])
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to add your user to the docker group.\n\n\
                     Try running manually:\n\
                     sudo usermod -aG docker {user}\n\n\
                     Then log out and back in for the change to take effect.\n\n\
                     Error: {e}"
                    )
                })?;
            Ok(format!(
                "Added {user} to docker group.\n\n\
                 Important: You need to log out and back in (or restart) for this to take effect.{}",
                if output.is_empty() {
                    String::new()
                } else {
                    format!("\n{output}")
                }
            ))
        }
        "install_docker" => {
            // Windows: Orca's own WSL distro, made with output streamed.
            #[cfg(target_os = "windows")]
            {
                let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
                let l = lines.clone();
                let say = move |m: String| l.lock().unwrap().push(m);
                crate::wsl::create(&say).await?;
                let log = lines.lock().unwrap().join("\n");
                Ok(log)
            }
            #[cfg(not(target_os = "windows"))]
            {
                let output = run_cmd("bash", &["-c", "curl -fsSL https://get.docker.com | sh"])
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "The Docker install script failed.\n\n\
                         You can try installing manually:\n\
                         curl -fsSL https://get.docker.com | sh\n\n\
                         Or see: https://docs.docker.com/engine/install/\n\n\
                         Error: {e}"
                        )
                    })?;
                Ok(format!("Docker installed:\n{output}"))
            }
        }
        "install_brew" => {
            let output = run_cmd("bash", &["-c", "/bin/bash -c \"$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)\""])
                .await
                .map_err(|e| anyhow::anyhow!(
                    "Homebrew installation failed.\n\n\
                     You can try installing manually by opening Terminal and running:\n\
                     /bin/bash -c \"$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)\"\n\n\
                     See: https://brew.sh\n\n\
                     Error: {e}"
                ))?;
            Ok(format!("Homebrew installed:\n{output}"))
        }
        "install_lima" => {
            let output = run_cmd("brew", &["install", "lima"]).await.map_err(|e| {
                anyhow::anyhow!(
                    "Failed to install Lima via Homebrew.\n\n\
                     You can try installing manually by running:\n\
                     brew install lima\n\n\
                     Make sure Homebrew is installed first (see https://brew.sh).\n\n\
                     Error: {e}"
                )
            })?;
            Ok(format!("Lima installed:\n{output}"))
        }
        "enable_wsl2" => {
            let output = run_cmd("wsl", &["--install"]).await.map_err(|e| {
                anyhow::anyhow!(
                    "Failed to enable WSL2.\n\n\
                     You can try enabling it manually:\n\
                     1. Open PowerShell as Administrator\n\
                     2. Run: wsl --install\n\
                     3. Restart your computer when prompted\n\n\
                     See: https://learn.microsoft.com/en-us/windows/wsl/install\n\n\
                     Error: {e}"
                )
            })?;
            Ok(format!(
                "WSL2 installation initiated.\n\n\
                 Important: You may need to restart your computer to complete the setup.\n\
                 After restarting, open the Microsoft Store and install Ubuntu if you haven't already.\n\
                 {output}"
            ))
        }
        "install_nvidia_toolkit" => {
            #[cfg(target_os = "windows")]
            let output = run_cmd("wsl", &["-d", "orca", "-u", "root", "--exec", "bash", "-c",
                "curl -fsSL https://nvidia.github.io/libnvidia-container/gpgkey | gpg --dearmor -o /usr/share/keyrings/nvidia-container-toolkit-keyring.gpg 2>/dev/null && \
                 curl -s -L https://nvidia.github.io/libnvidia-container/stable/deb/nvidia-container-toolkit.list | sed 's#deb https://#deb [signed-by=/usr/share/keyrings/nvidia-container-toolkit-keyring.gpg] https://#g' | tee /etc/apt/sources.list.d/nvidia-container-toolkit.list > /dev/null && \
                 apt-get update && apt-get install -y nvidia-container-toolkit && \
                 nvidia-ctk runtime configure --runtime=docker && \
                 systemctl restart docker"
            ]).await.map_err(|e| anyhow::anyhow!("NVIDIA Container Toolkit install failed: {e}"))?;

            #[cfg(not(target_os = "windows"))]
            let output = run_cmd("bash", &["-c",
                "curl -fsSL https://nvidia.github.io/libnvidia-container/gpgkey | sudo gpg --dearmor -o /usr/share/keyrings/nvidia-container-toolkit-keyring.gpg 2>/dev/null && \
                 curl -s -L https://nvidia.github.io/libnvidia-container/stable/deb/nvidia-container-toolkit.list | sed 's#deb https://#deb [signed-by=/usr/share/keyrings/nvidia-container-toolkit-keyring.gpg] https://#g' | sudo tee /etc/apt/sources.list.d/nvidia-container-toolkit.list > /dev/null && \
                 sudo apt-get update && sudo apt-get install -y nvidia-container-toolkit && \
                 sudo nvidia-ctk runtime configure --runtime=docker && \
                 sudo systemctl restart docker"
            ]).await.map_err(|e| anyhow::anyhow!("NVIDIA Container Toolkit install failed: {e}"))?;

            Ok(format!(
                "NVIDIA Container Toolkit installed!\n\nRestart any running Ollama containers to use GPU.\n\n{output}"
            ))
        }
        "install_helm" => {
            #[cfg(target_os = "windows")]
            let output = run_cmd(
                "wsl",
                &[
                    "-d",
                    "orca",
                    "-u",
                    "root",
                    "--exec",
                    "bash",
                    "-c",
                    "curl -fsSL https://raw.githubusercontent.com/helm/helm/main/scripts/get-helm-3 | bash",
                ],
            )
            .await
            .map_err(|e| anyhow::anyhow!("Helm install failed: {e}"))?;

            #[cfg(not(target_os = "windows"))]
            let output = run_cmd(
                "bash",
                &[
                    "-c",
                    "curl -fsSL https://raw.githubusercontent.com/helm/helm/main/scripts/get-helm-3 | sudo bash",
                ],
            )
            .await
            .map_err(|e| anyhow::anyhow!("Helm install failed: {e}"))?;

            Ok(format!("Helm installed!\n\n{output}"))
        }
        // Long-running setup actions — these should use the SSE streaming endpoint.
        // If we reach here it means streaming failed; run the core steps directly.
        "setup_docker_macos" => {
            let mut output = String::new();
            output.push_str(">>> Setting up Docker on macOS via Lima\n\n");

            // Check/install Homebrew
            if run_cmd("brew", &["--version"]).await.is_err() {
                output.push_str("Installing Homebrew...\n");
                let _ = run_cmd("sh", &["-c", "/bin/bash -c \"$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)\""]).await
                    .map_err(|e| { output.push_str(&format!("Homebrew install failed: {e}\n")); })
                    .ok();
            } else {
                output.push_str("Homebrew: installed\n");
            }

            // Install Lima + Docker CLI + Docker Compose + Buildx
            let lima_ok = run_cmd("limactl", &["--version"]).await.is_ok();
            // Homebrew's docker, compose and buildx also where Docker Desktop's
            // answer (see `docker_cli_needs`).
            let cli_needs = docker_cli_needs().await;
            {
                let mut pkgs: Vec<&str> = Vec::new();
                if !lima_ok {
                    pkgs.push("lima");
                }
                pkgs.extend(cli_needs.formulae());
                if pkgs.is_empty() {
                    output.push_str("Lima, Docker CLI, Compose, and Buildx: installed\n");
                } else {
                    output.push_str(&format!("Installing {}...\n", pkgs.join(", ")));
                    match run_cmd("brew", &[&["install"][..], &pkgs].concat()).await {
                        Ok(o) => output.push_str(&format!("{o}\n")),
                        Err(e) => output.push_str(&format!("brew install failed: {e}\n")),
                    }
                    // Compose and buildx as CLI plugins
                    for line in link_brew_plugins(&cli_needs.plugins()).await {
                        output.push_str(&format!("{line}\n"));
                    }
                }
            }

            // Create/start Lima VM
            let vms = run_cmd("limactl", &["list", "--format", "{{.Name}}"])
                .await
                .unwrap_or_default();
            let vm_name = if vms.lines().any(|l| l.trim() == "orca") {
                "orca"
            } else if vms.lines().any(|l| l.trim() == "docker") {
                "docker"
            } else {
                "orca"
            };
            if !vms
                .lines()
                .any(|l| l.trim() == "orca" || l.trim() == "docker" || l.trim() == "default")
            {
                output.push_str("Creating Lima VM 'orca'...\n");
                let lima_memory_default = detect_lima_memory_default().await;
                let lima_memory_arg = format!("--memory={}", lima_memory_default.memory_gib);
                output.push_str(&describe_lima_memory_default(lima_memory_default));
                // Same args as the streaming path, via the shared ORCA_* consts
                // (26.04 + vsock; no HWE-kernel install).
                let orca_provision = orca_provision_setarg();
                match run_cmd(
                    "limactl",
                    &[
                        "create",
                        "--name=orca",
                        "--vm-type=vz",
                        "--rosetta",
                        "--mount-writable",
                        "--mount-type=virtiofs",
                        lima_memory_arg.as_str(),
                        "--cpus=4",
                        "--set",
                        ORCA_IMAGES,
                        "--set",
                        ORCA_SSH_OVER_VSOCK,
                        "--set",
                        ORCA_PORT_FORWARDS,
                        "--set",
                        ORCA_MOUNTS,
                        "--set",
                        orca_provision.as_str(),
                        "template:docker",
                    ],
                )
                .await
                {
                    Ok(_) => {
                        output.push_str("VM created.\n");
                        if let Some(p) = lima_generation_path("orca") {
                            let _ = std::fs::write(&p, format!("{ORCA_VM_GENERATION}\n"));
                        }
                    }
                    Err(e) => output.push_str(&format!("VM creation failed: {e}\n")),
                }
            }

            output.push_str(&format!("Starting Lima VM '{vm_name}'...\n"));
            let _ = run_cmd("limactl", &["start", vm_name]).await;

            // (No kernel-activation reboot — 26.04 ships kernel 7.0 with native
            // idmapped overlayfs.)

            // Verify
            match run_cmd("docker", &["info", "--format", "{{.ServerVersion}}"]).await {
                Ok(v) => output.push_str(&format!("\nDocker {} is ready!\n", v.trim())),
                Err(_) => output.push_str("\nDocker may still be starting. Restart Orca in a moment.\n"),
            }

            Ok(output)
        }
        #[cfg(target_os = "macos")]
        "repair_lima_orca" => {
            let mut output = String::new();
            output.push_str(">>> Repairing Lima VM\n");
            let (vm, status) = find_lima_vm_for_repair()
                .await
                .ok_or_else(|| anyhow::anyhow!("No Lima VM exists to repair"))?;
            output.push_str(&format!("VM '{vm}' status: {status}\n"));
            let _vm_lock = orca_core::vm_boot::take_vm().await;
            let _ = stop_lima_vm(&vm).await;
            output.push_str("Stopped.\n");

            let home = std::env::var("HOME").unwrap_or_default();
            let dir = format!("{home}/.lima/{vm}");
            let _ = std::fs::remove_dir_all(format!("{dir}/sock"));
            for f in [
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
            ] {
                let _ = std::fs::remove_file(format!("{dir}/{f}"));
            }
            output.push_str("Removed stale state files.\n");

            match run_cmd("limactl", &["start", "--timeout", "5m", &vm]).await {
                Ok(o) => output.push_str(&format!("Started:\n{o}\n")),
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "Repair failed at start step: {e}\n\
                         Try the streaming Repair from the Environment page, or 'Recreate VM'."
                    ));
                }
            }
            Ok(output)
        }
        #[cfg(target_os = "macos")]
        "recreate_lima_orca" => {
            // Non-streaming fallback for the destructive recreate (the GUI uses
            // the streaming path; this only runs if the SSE stream itself
            // failed). Confirmation already happened in the GUI.
            for name in ["orca", "docker", "default"] {
                let _ = run_cmd("limactl", &["stop", "-f", name]).await;
                let _ = run_cmd("limactl", &["delete", "-f", name]).await;
            }
            // Delegate to setup, which recreates when no instance is present.
            Box::pin(run_fix("setup_docker_macos")).await
        }
        #[cfg(target_os = "macos")]
        "update_docker_engine" => {
            // Same steps as the streaming path, with the output collected.
            let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(256);
            let collect = async move {
                let mut output = String::new();
                while let Some(line) = rx.recv().await {
                    output.push_str(&line);
                    if !line.ends_with('\n') {
                        output.push('\n');
                    }
                }
                output
            };
            let (run, output) = tokio::join!(Box::pin(run_fix_streaming("update_docker_engine", tx)), collect);
            run?;
            Ok(output)
        }
        #[cfg(target_os = "macos")]
        "setup_docker_cli" => {
            // Same steps as the streaming path, with the output collected.
            let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(256);
            let collect = async move {
                let mut output = String::new();
                while let Some(line) = rx.recv().await {
                    output.push_str(&line);
                    if !line.ends_with('\n') {
                        output.push('\n');
                    }
                }
                output
            };
            let (run, output) = tokio::join!(Box::pin(run_fix_streaming("setup_docker_cli", tx)), collect);
            run?;
            Ok(output)
        }
        _ => anyhow::bail!("Unknown fix action: {action}"),
    }
}

// ==================== System Health ====================

/// Disk usage from the engine's `GET /system/df`, summed the way the engine
/// itself sums it for `docker system df` (API 1.52 `ImageUsage` etc.).
pub fn summarize_disk_usage(df: &bollard::models::SystemDataUsageResponse) -> DiskUsage {
    let known = |n: i64| u64::try_from(n).unwrap_or(0);

    // Images: all layers; the unique part of images no container uses is reclaimable.
    let images_size = known(df.layers_size.unwrap_or(0));
    let images_reclaimable: u64 = df
        .images
        .iter()
        .flatten()
        .filter(|i| i.containers == 0 && i.size >= 0 && i.shared_size >= 0)
        .map(|i| known(i.size - i.shared_size))
        .sum();

    // Containers: writable layers; those of stopped containers are reclaimable.
    let mut containers_size = 0;
    let mut containers_reclaimable = 0;
    for c in df.containers.iter().flatten() {
        let size = known(c.size_rw.unwrap_or(0));
        containers_size += size;
        if !matches!(c.state.as_deref(), Some("running" | "paused" | "restarting")) {
            containers_reclaimable += size;
        }
    }

    // Volumes: those no container references are reclaimable.
    let mut volumes_size = 0;
    let mut volumes_reclaimable = 0;
    for v in df.volumes.iter().flatten() {
        let Some(usage) = &v.usage_data else { continue };
        let size = known(usage.size);
        volumes_size += size;
        if usage.ref_count < 1 {
            volumes_reclaimable += size;
        }
    }

    // Build cache: all records; unshared ones not in use are reclaimable.
    let mut build_cache_size = 0;
    let mut build_cache_reclaimable = 0;
    for b in df.build_cache.iter().flatten() {
        let size = known(b.size.unwrap_or(0));
        build_cache_size += size;
        if b.shared != Some(true) && b.in_use != Some(true) {
            build_cache_reclaimable += size;
        }
    }

    DiskUsage {
        images_size_bytes: images_size,
        containers_size_bytes: containers_size,
        volumes_size_bytes: volumes_size,
        build_cache_size_bytes: build_cache_size,
        total_size_bytes: images_size + containers_size + volumes_size + build_cache_size,
        reclaimable_bytes: images_reclaimable + containers_reclaimable + volumes_reclaimable + build_cache_reclaimable,
        computed_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs()),
    }
}

/// Get system resource info.
/// Host CPU, memory and disk. Read through the OS's own APIs rather than by
/// running `sysctl`/`vm_stat`/`df` or PowerShell: health is polled, and each
/// of those cost a process (PowerShell most of a CPU second).
pub async fn get_system_resources() -> Option<SystemResources> {
    tokio::task::spawn_blocking(system_resources).await.ok()
}

/// Total and available bytes of the system drive, as `df /` or drive C:
/// reported them. On Unix one `statvfs` of `/`: listing every disk (as
/// sysinfo does) took most of a health check's CPU.
#[cfg(unix)]
#[allow(clippy::useless_conversion)] // the field widths differ by platform
fn system_disk_space() -> (u64, u64) {
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a zeroed struct for the kernel to fill.
    if unsafe { libc::statvfs(c"/".as_ptr(), &mut st) } != 0 {
        return (0, 0);
    }
    let fragment = u64::from(st.f_frsize);
    (u64::from(st.f_blocks) * fragment, u64::from(st.f_bavail) * fragment)
}

#[cfg(not(unix))]
fn system_disk_space() -> (u64, u64) {
    let root = std::path::Path::new("C:\\");
    sysinfo::Disks::new_with_refreshed_list()
        .list()
        .iter()
        .find(|d| d.mount_point() == root)
        .map(|d| (d.total_space(), d.available_space()))
        .unwrap_or((0, 0))
}

fn system_resources() -> SystemResources {
    let cpu_count = std::thread::available_parallelism()
        .map(|p| p.get() as u32)
        .unwrap_or(1);

    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    let memory_total = sys.total_memory();
    // sysinfo's macOS "available" subtracts compressed pages from free +
    // inactive and bottoms out at 0 under memory compression; total minus
    // used (active, wired, compressed) is what Activity Monitor implies.
    let memory_available = if cfg!(target_os = "macos") {
        memory_total.saturating_sub(sys.used_memory())
    } else {
        sys.available_memory()
    };

    let (disk_total, disk_free) = system_disk_space();

    let disk_usage_percent = if disk_total > 0 {
        ((disk_total - disk_free) as f64 / disk_total as f64) * 100.0
    } else {
        0.0
    };

    SystemResources {
        cpu_count,
        memory_total_bytes: memory_total,
        memory_available_bytes: memory_available,
        disk_total_bytes: disk_total,
        disk_free_bytes: disk_free,
        disk_usage_percent,
    }
}

/// System health from the host's side: memory, disk and GPU, plus the
/// warnings they raise. The caller knows whether the engine is reachable and
/// passes that in with the engine's (cached) disk usage; it also fills the
/// engine version (`docker_version`, `os`, `arch`) from its runtime
/// connection. This check is polled, so it starts no `docker` processes.
pub async fn check_system_health(connected: bool, disk: Option<DiskUsage>) -> SystemHealth {
    let cli = detect_cli().await;
    let resources = get_system_resources().await;

    let mut warnings = Vec::new();
    if !connected {
        warnings.push(format!(
            "{} is not running or not reachable",
            if cli == "podman" { "Podman" } else { "Docker" }
        ));
    }
    if let Some(ref res) = resources {
        // macOS: the VM's disk is a file that grows as it's used. Without room
        // to grow, its writes fail, Linux sees I/O errors and marks its
        // filesystem as damaged, and the next boot stops for a disk check.
        let free_gib = res.disk_free_bytes / (1024 * 1024 * 1024);
        if cfg!(target_os = "macos") && res.disk_total_bytes > 0 && free_gib < 15 {
            warnings.push(format!(
                "Only {free_gib} GB free on this Mac. Orca's VM needs room for its disk to grow: \
                 when it runs out, the VM's disk fails. Free up space, or prune images."
            ));
        } else if res.disk_usage_percent > 90.0 {
            warnings.push("Disk usage is above 90% — consider pruning images".to_string());
        }
        if res.memory_available_bytes < 512 * 1024 * 1024 {
            warnings.push("Less than 512MB memory available".to_string());
        }
    }
    if let Some(ref du) = disk
        && du.reclaimable_bytes > 5 * 1024 * 1024 * 1024
    {
        let gb = du.reclaimable_bytes / (1024 * 1024 * 1024);
        warnings.push(format!("{gb}GB of Docker storage is reclaimable — consider pruning"));
    }

    // GPU info (if NVIDIA GPU available)
    let gpu = get_gpu_info().await;

    SystemHealth {
        docker_connected: connected,
        docker_version: None,
        disk_usage: disk,
        system_resources: resources,
        warnings,
        gpu,
        os: None,
        arch: None,
    }
}

/// Whether `nvidia-smi` runs here, probed once: health is polled, and most
/// hosts have no NVIDIA GPU.
async fn has_nvidia_smi() -> bool {
    static PROBE: OnceCell<bool> = OnceCell::const_new();
    *PROBE
        .get_or_init(|| async {
            if cfg!(target_os = "windows") {
                run_cmd("wsl", &["-d", "orca", "-u", "root", "--exec", "nvidia-smi", "-L"])
                    .await
                    .is_ok()
            } else {
                run_cmd("nvidia-smi", &["-L"]).await.is_ok()
            }
        })
        .await
}

async fn get_gpu_info() -> Option<GpuInfo> {
    if !has_nvidia_smi().await {
        return None;
    }
    let output = if cfg!(target_os = "windows") {
        run_cmd(
            "wsl",
            &[
                "-d",
                "orca",
                "-u",
                "root",
                "--exec",
                "nvidia-smi",
                "--query-gpu=name,memory.used,memory.total,utilization.gpu",
                "--format=csv,noheader,nounits",
            ],
        )
        .await
    } else {
        run_cmd(
            "nvidia-smi",
            &[
                "--query-gpu=name,memory.used,memory.total,utilization.gpu",
                "--format=csv,noheader,nounits",
            ],
        )
        .await
    };

    let text = output.ok()?;
    let parts: Vec<&str> = text.trim().split(", ").collect();
    if parts.len() >= 4 {
        Some(GpuInfo {
            name: parts[0].trim().to_string(),
            memory_used_mb: parts[1].trim().parse().unwrap_or(0),
            memory_total_mb: parts[2].trim().parse().unwrap_or(0),
            utilization_percent: parts[3].trim().parse().unwrap_or(0),
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vm_that_is_booting_is_starting_not_broken() {
        use LimaDown::*;
        // After a Mac restart: Lima says Broken while the daemon brings it up.
        assert_eq!(classify_lima_down("Broken", true, false, false, false), Starting);
        assert_eq!(classify_lima_down("Stopped", true, false, true, false), Starting);
        // A boot underway (its host agent runs) that the daemon didn't start.
        assert_eq!(classify_lima_down("Broken", false, true, false, false), Starting);
        // A boot stuck at a prompt needs Rescue, even while starting.
        assert_eq!(classify_lima_down("Running", true, true, false, true), Rescue);
        assert_eq!(classify_lima_down("Running", false, true, false, true), Rescue);
        // Once the daemon gave up: what it was before.
        assert_eq!(classify_lima_down("Broken", false, false, false, false), Repair);
        assert_eq!(classify_lima_down("Running", false, true, false, false), Repair);
        assert_eq!(classify_lima_down("Broken", false, false, true, false), Recreate);
    }

    #[cfg(unix)]
    #[test]
    fn links_into_docker_desktop() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Docker.app/Contents/Resources/bin");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("docker"), "").unwrap();
        std::fs::write(dir.path().join("docker-brew"), "").unwrap();

        let to_desktop = dir.path().join("docker");
        std::os::unix::fs::symlink(app.join("docker"), &to_desktop).unwrap();
        assert!(from_docker_desktop(&to_desktop));

        let to_brew = dir.path().join("docker-other");
        std::os::unix::fs::symlink(dir.path().join("docker-brew"), &to_brew).unwrap();
        assert!(!from_docker_desktop(&to_brew));

        // A link left behind by an uninstalled Docker.app leads nowhere.
        let dangling = dir.path().join("docker-gone");
        std::os::unix::fs::symlink(dir.path().join("Gone.app/docker"), &dangling).unwrap();
        assert!(!from_docker_desktop(&dangling));
    }

    #[test]
    fn docker_cli_needs_formulae_and_plugins() {
        let none = DockerCliNeeds::default();
        assert!(none.formulae().is_empty() && none.plugins().is_empty());
        let compose = DockerCliNeeds {
            compose: true,
            ..Default::default()
        };
        assert_eq!(compose.formulae(), ["docker-compose"]);
        assert_eq!(compose.plugins(), ["docker-compose"]);
        let all = DockerCliNeeds {
            cli: true,
            compose: true,
            buildx: true,
        };
        assert_eq!(all.formulae(), ["docker", "docker-compose", "docker-buildx"]);
        assert_eq!(all.plugins(), ["docker-compose", "docker-buildx"]);
    }

    #[test]
    fn rootless_leak_versions() {
        for leaky in ["29.5.3", "29.6.1", "29.9.0", "28.5.2", "v29.8.10"] {
            assert!(engine_has_rootless_leak(leaky), "{leaky}");
        }
        for fixed in ["29.9.1", "29.10.0", "30.0", "30.0.0-rc.1"] {
            assert!(!engine_has_rootless_leak(fixed), "{fixed}");
        }
        assert!(!engine_has_rootless_leak(""));
        assert!(!engine_has_rootless_leak("dev"));
    }

    #[test]
    fn extended_path_includes_homebrew() {
        let path = extended_path();
        assert!(
            path.contains("/opt/homebrew/bin"),
            "extended_path should include /opt/homebrew/bin, got: {}",
            path
        );
    }

    #[test]
    fn detect_platform_returns_valid() {
        let platform = detect_platform();
        assert!(
            ["linux", "macos", "windows", "unknown"].contains(&platform.as_str()),
            "detect_platform should return a known platform, got: {}",
            platform
        );
    }

    #[test]
    fn summarize_disk_usage_matches_docker_system_df() {
        use bollard::models::*;
        let df = SystemDataUsageResponse {
            layers_size: Some(1000),
            images: Some(vec![
                // used by a container: not reclaimable
                ImageSummary {
                    size: 500,
                    shared_size: 200,
                    containers: 1,
                    ..Default::default()
                },
                ImageSummary {
                    size: 400,
                    shared_size: 0,
                    containers: 0,
                    ..Default::default()
                },
                // sizes unknown: not counted
                ImageSummary {
                    size: -1,
                    shared_size: -1,
                    containers: 0,
                    ..Default::default()
                },
            ]),
            containers: Some(vec![
                ContainerSummary {
                    size_rw: Some(10),
                    state: Some("running".into()),
                    ..Default::default()
                },
                ContainerSummary {
                    size_rw: Some(20),
                    state: Some("exited".into()),
                    ..Default::default()
                },
                ContainerSummary {
                    size_rw: None,
                    state: Some("created".into()),
                    ..Default::default()
                },
            ]),
            volumes: Some(vec![
                Volume {
                    usage_data: Some(VolumeUsageData {
                        size: 100,
                        ref_count: 1,
                    }),
                    ..Default::default()
                },
                Volume {
                    usage_data: Some(VolumeUsageData { size: 50, ref_count: 0 }),
                    ..Default::default()
                },
                Volume {
                    usage_data: Some(VolumeUsageData { size: -1, ref_count: 0 }),
                    ..Default::default()
                },
                Volume {
                    usage_data: None,
                    ..Default::default()
                },
            ]),
            build_cache: Some(vec![
                BuildCache {
                    size: Some(7),
                    in_use: Some(true),
                    shared: Some(false),
                    ..Default::default()
                },
                BuildCache {
                    size: Some(5),
                    in_use: Some(false),
                    shared: Some(false),
                    ..Default::default()
                },
                BuildCache {
                    size: Some(9),
                    in_use: Some(false),
                    shared: Some(true),
                    ..Default::default()
                },
            ]),
        };
        let du = summarize_disk_usage(&df);
        assert_eq!(du.images_size_bytes, 1000);
        assert_eq!(du.containers_size_bytes, 30);
        assert_eq!(du.volumes_size_bytes, 150);
        assert_eq!(du.build_cache_size_bytes, 21);
        assert_eq!(du.total_size_bytes, 1201);
        // unused image 400, stopped container 20, unreferenced volume 50, idle unshared build cache 5
        assert_eq!(du.reclaimable_bytes, 400 + 20 + 50 + 5);
        assert!(du.computed_at.is_some());
    }

    #[test]
    fn summarize_disk_usage_of_an_empty_engine() {
        let du = summarize_disk_usage(&Default::default());
        assert_eq!((du.total_size_bytes, du.reclaimable_bytes), (0, 0));
    }

    #[test]
    fn recommended_lima_memory_scales_with_host_memory() {
        assert_eq!(recommended_lima_memory_gib(8), 4);
        assert_eq!(recommended_lima_memory_gib(16), 8);
        assert_eq!(recommended_lima_memory_gib(24), 12);
        assert_eq!(recommended_lima_memory_gib(32), 16);
        assert_eq!(recommended_lima_memory_gib(64), 16);
    }

    #[test]
    fn recommended_lima_memory_keeps_room_for_small_hosts() {
        assert_eq!(recommended_lima_memory_gib(0), 8);
        assert_eq!(recommended_lima_memory_gib(4), 2);
        assert_eq!(recommended_lima_memory_gib(6), 4);
    }
}
