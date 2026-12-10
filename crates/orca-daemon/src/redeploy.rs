//! Recreating a container on a new image, for auto-deploy (registry
//! webhooks, image updates).
//!
//! A compose service is recreated by compose itself, from its project's
//! files, so nothing compose knows about is lost. Any other container is
//! recreated through the engine's API from everything its inspect shows
//! (`Config`, `HostConfig`, every network), and the old one is kept, renamed
//! and stopped, until the new one runs: a failed create or start puts the old
//! one back.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use bollard::Docker;
use bollard::container::{
    Config, CreateContainerOptions, NetworkingConfig, RemoveContainerOptions, RenameContainerOptions,
    StopContainerOptions,
};
use bollard::models::{ContainerInspectResponse, EndpointSettings, HostConfig, ImageConfig, MountPointTypeEnum};
use bollard::network::ConnectNetworkOptions;

use crate::state::AppState;

const PROJECT: &str = "com.docker.compose.project";
const SERVICE: &str = "com.docker.compose.service";
const WORKING_DIR: &str = "com.docker.compose.project.working_dir";
const CONFIG_FILES: &str = "com.docker.compose.project.config_files";
const ENV_FILES: &str = "com.docker.compose.project.environment_file";
const ONEOFF: &str = "com.docker.compose.oneoff";

/// Recreate `container_id` on `new_image` (already pulled). Returns the new
/// container's ID.
pub(crate) async fn redeploy_container(state: &AppState, container_id: &str, new_image: &str) -> Result<String> {
    let docker = state.rt().await.docker.clone();
    let info = docker
        .inspect_container(container_id, None)
        .await
        .context("Failed to inspect container")?;
    let labels = info.config.as_ref().and_then(|c| c.labels.clone()).unwrap_or_default();
    // On Windows compose records Linux paths; read them as Windows sees them.
    let labels = orca_backend_common::wsl::host_labels(labels);
    if let Some(target) = ComposeTarget::from_labels(&labels) {
        if target.files_exist() {
            return redeploy_compose(state, &docker, &target).await;
        }
        tracing::warn!(
            "Auto-deploy: {}'s compose files in {} are gone; recreating its container from its settings",
            target.project,
            target.dir
        );
    }
    redeploy_plain(&docker, info, new_image).await
}

// --- compose -----------------------------------------------------------------

/// A compose service, as its container's labels describe it.
#[derive(Debug, PartialEq)]
struct ComposeTarget {
    project: String,
    service: String,
    dir: String,
    files: Vec<String>,
    env_files: Vec<String>,
}

impl ComposeTarget {
    fn from_labels(labels: &HashMap<String, String>) -> Option<Self> {
        let get = |k: &str| labels.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
        if get(ONEOFF).is_some_and(|v| v.eq_ignore_ascii_case("true")) {
            return None; // `compose run`: not a service
        }
        let list = |k: &str| -> Vec<String> {
            get(k)
                .map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let files = list(CONFIG_FILES);
        if files.is_empty() {
            return None;
        }
        Some(Self {
            project: get(PROJECT)?.to_string(),
            service: get(SERVICE)?.to_string(),
            dir: get(WORKING_DIR)?.to_string(),
            files,
            env_files: list(ENV_FILES),
        })
    }

    fn files_exist(&self) -> bool {
        Path::new(&self.dir).is_dir() && self.files.iter().all(|f| Path::new(f).is_file())
    }

    /// `-p <project> -f <file>… [--env-file <file>…]`, as the project was
    /// started.
    fn project_args(&self) -> Vec<String> {
        let mut args = vec!["-p".to_string(), self.project.clone()];
        for f in &self.files {
            args.extend(["-f".to_string(), f.clone()]);
        }
        // Compose records the `.env` it read too; one that's gone since is
        // left out rather than failing the deploy.
        for f in self.env_files.iter().filter(|f| Path::new(f).is_file()) {
            args.extend(["--env-file".to_string(), f.clone()]);
        }
        args
    }

    fn pull_args(&self) -> Vec<String> {
        let mut args = self.project_args();
        args.extend(["pull".into(), "--quiet".into(), self.service.clone()]);
        args
    }

    fn up_args(&self) -> Vec<String> {
        let mut args = self.project_args();
        args.extend(["up".into(), "-d".into(), "--no-deps".into(), self.service.clone()]);
        args
    }
}

async fn redeploy_compose(state: &AppState, docker: &Docker, target: &ComposeTarget) -> Result<String> {
    let dir = Path::new(&target.dir);
    tracing::info!(
        "Auto-deploy: recreating service {} of compose project {}",
        target.service,
        target.project
    );
    // The image the webhook named is pulled already, with Orca's registry
    // login; this pulls the one the compose file names, should it differ.
    // A failure here (no `docker login`, a build-only service) leaves the
    // local image to use.
    if let Err(e) = crate::dev::ops::compose_ok(state, dir, &target.pull_args(), None).await {
        tracing::warn!(
            "Auto-deploy: compose pull of {}/{} failed, using the local image: {e}",
            target.project,
            target.service
        );
    }
    crate::dev::ops::compose_ok(state, dir, &target.up_args(), None)
        .await
        .with_context(|| format!("compose up of {}/{} failed", target.project, target.service))?;

    // The service's container now, for the deploy record.
    let filters = HashMap::from([(
        "label".to_string(),
        vec![
            format!("{PROJECT}={}", target.project),
            format!("{SERVICE}={}", target.service),
        ],
    )]);
    let containers = docker
        .list_containers(Some(bollard::container::ListContainersOptions::<String> {
            all: false,
            filters,
            ..Default::default()
        }))
        .await
        .context("Failed to list the service's containers")?;
    containers
        .into_iter()
        .find_map(|c| c.id)
        .ok_or_else(|| anyhow::anyhow!("compose up left no running container for {}", target.service))
}

// --- plain containers --------------------------------------------------------

/// What creating the replacement takes: the create body (with the first
/// network), and the other networks to connect before it starts.
#[derive(Debug)]
struct CreatePlan {
    config: Config<String>,
    extra_networks: Vec<(String, EndpointSettings)>,
}

/// The create config for a container like the inspected one, on `new_image`.
///
/// `Config` and `HostConfig` are taken whole, minus what came from the old
/// image (`image_defaults`), so the new image's own env, command, labels and
/// so on apply. Anonymous volumes are carried over by name so their data
/// stays. Every network is kept with its aliases and any address the user
/// asked for; the addresses the engine handed out are left for it to assign
/// again.
fn create_plan(
    info: &ContainerInspectResponse,
    image_defaults: Option<&ImageConfig>,
    new_image: &str,
) -> Result<CreatePlan> {
    let old_id = info.id.clone().unwrap_or_default();
    let short_id: String = old_id.chars().take(12).collect();
    let container_config = info.config.clone().context("The container has no config")?;
    let mut config: Config<String> = container_config.into();
    config.image = Some(new_image.to_string());

    // Docker names an unnamed host after the container's ID; the new one
    // gets its own.
    if config
        .hostname
        .as_deref()
        .is_some_and(|h| !short_id.is_empty() && old_id.starts_with(h))
    {
        config.hostname = None;
    }
    if let Some(image) = image_defaults {
        strip_image_defaults(&mut config, image);
    }

    let mut host_config: HostConfig = info.host_config.clone().unwrap_or_default();
    keep_anonymous_volumes(info, &mut host_config);
    let network_mode = host_config.network_mode.clone().unwrap_or_default();
    config.host_config = Some(host_config);

    // Networks: none for host/none/container:… modes, which carry their own.
    let joins_networks = !(network_mode == "host" || network_mode == "none" || network_mode.starts_with("container:"));
    let mut networks: Vec<(String, EndpointSettings)> = if joins_networks {
        info.network_settings
            .as_ref()
            .and_then(|n| n.networks.clone())
            .unwrap_or_default()
            .into_iter()
            .map(|(name, ep)| {
                let ep = endpoint_for_create(&name, ep, &old_id, &short_id);
                (name, ep)
            })
            .collect()
    } else {
        Vec::new()
    };
    // The network named by NetworkMode goes in the create call (older
    // engines take only one there); the rest are connected after.
    networks.sort_by(|a, b| a.0.cmp(&b.0));
    let primary_name = if network_mode == "default" {
        "bridge"
    } else {
        network_mode.as_str()
    };
    let primary = networks.iter().position(|(n, _)| n == primary_name).unwrap_or(0);
    if !networks.is_empty() {
        let (name, ep) = networks.remove(primary);
        config.networking_config = Some(NetworkingConfig {
            endpoints_config: HashMap::from([(name, ep)]),
        });
    }
    Ok(CreatePlan {
        config,
        extra_networks: networks,
    })
}

/// An inspected network endpoint as a create/connect asks for it.
fn endpoint_for_create(network: &str, ep: EndpointSettings, old_id: &str, short_id: &str) -> EndpointSettings {
    // Older engines list the container's own ID among its aliases; the
    // default bridge takes no aliases at all.
    let aliases = if network == "bridge" {
        None
    } else {
        ep.aliases
            .map(|a| {
                a.into_iter()
                    .filter(|x| x != short_id && x != old_id)
                    .collect::<Vec<_>>()
            })
            .filter(|a| !a.is_empty())
    };
    EndpointSettings {
        ipam_config: ep.ipam_config,
        links: ep.links.filter(|l| !l.is_empty()),
        aliases,
        driver_opts: ep.driver_opts,
        ..Default::default()
    }
}

/// Drop what the container only has because the old image set it, so the
/// new image's values apply.
fn strip_image_defaults(config: &mut Config<String>, image: &ImageConfig) {
    if let (Some(env), Some(defaults)) = (config.env.as_mut(), image.env.as_ref()) {
        env.retain(|e| !defaults.contains(e));
    }
    if let (Some(labels), Some(defaults)) = (config.labels.as_mut(), image.labels.as_ref()) {
        labels.retain(|k, v| defaults.get(k) != Some(v));
    }
    if let (Some(ports), Some(defaults)) = (config.exposed_ports.as_mut(), image.exposed_ports.as_ref()) {
        ports.retain(|p, _| !defaults.contains_key(p));
    }
    if let (Some(volumes), Some(defaults)) = (config.volumes.as_mut(), image.volumes.as_ref()) {
        volumes.retain(|v, _| !defaults.contains_key(v));
    }
    // A different entrypoint means the command was chosen for it: keep both.
    if config.entrypoint == image.entrypoint {
        config.entrypoint = None;
        if config.cmd == image.cmd {
            config.cmd = None;
        }
    }
    if config.working_dir == image.working_dir {
        config.working_dir = None;
    }
    if config.user == image.user {
        config.user = None;
    }
    if config.healthcheck == image.healthcheck {
        config.healthcheck = None;
    }
    if config.stop_signal == image.stop_signal {
        config.stop_signal = None;
    }
    if config.shell == image.shell {
        config.shell = None;
    }
    if config.on_build == image.on_build {
        config.on_build = None;
    }
}

/// An anonymous volume (an image's `VOLUME`, or `-v /data`) is new for each
/// container; mount the old one by name so its data comes along.
fn keep_anonymous_volumes(info: &ContainerInspectResponse, host_config: &mut HostConfig) {
    let mut taken: Vec<String> = host_config
        .binds
        .iter()
        .flatten()
        .filter_map(|b| b.split(':').nth(1).map(str::to_string))
        .chain(host_config.mounts.iter().flatten().filter_map(|m| m.target.clone()))
        .collect();
    for m in info.mounts.iter().flatten() {
        if m.typ != Some(MountPointTypeEnum::VOLUME) {
            continue;
        }
        let (Some(name), Some(dest)) = (m.name.as_deref(), m.destination.as_deref()) else {
            continue;
        };
        if name.is_empty() || taken.iter().any(|t| t == dest) {
            continue;
        }
        let ro = if m.rw == Some(false) { ":ro" } else { "" };
        host_config
            .binds
            .get_or_insert_with(Vec::new)
            .push(format!("{name}:{dest}{ro}"));
        taken.push(dest.to_string());
    }
}

/// The name the old container waits under while its replacement starts.
fn parked_name(name: &str, ts: u64) -> String {
    format!("{name}-orca-old-{ts}")
}

async fn redeploy_plain(docker: &Docker, info: ContainerInspectResponse, new_image: &str) -> Result<String> {
    let old_id = info.id.clone().context("The container has no ID")?;
    let name = info
        .name
        .clone()
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_string();
    anyhow::ensure!(!name.is_empty(), "The container has no name");
    let was_running = info.state.as_ref().and_then(|s| s.running).unwrap_or(false);

    // The old image's own settings, to tell them from the container's.
    let image_defaults = match info.image.as_deref() {
        Some(image) => docker.inspect_image(image).await.ok().and_then(|i| i.config),
        None => None,
    };
    let plan = create_plan(&info, image_defaults.as_ref(), new_image)?;
    let stop_timeout = info.config.as_ref().and_then(|c| c.stop_timeout).unwrap_or(10);

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let parked = parked_name(&name, ts);
    docker
        .rename_container(&old_id, RenameContainerOptions { name: parked.as_str() })
        .await
        .context("Failed to rename the old container")?;

    let mut new_id: Option<String> = None;
    let result = replace(docker, &old_id, &name, plan, stop_timeout, &mut new_id).await;
    match result {
        Ok(id) => {
            // The new one runs; only now does the old one go (its named and
            // anonymous volumes stay, the new one uses them).
            if let Err(e) = docker
                .remove_container(
                    &old_id,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await
            {
                tracing::warn!("Auto-deploy: couldn't remove the old container {parked}: {e}");
            }
            Ok(id)
        }
        Err(e) => {
            let restored = roll_back(docker, &old_id, &name, new_id.as_deref(), was_running).await;
            match restored {
                Ok(()) => Err(e.context(format!("{name} was put back as it was"))),
                Err(r) => Err(e.context(format!(
                    "putting the old container back failed too ({r:#}); it is {parked}"
                ))),
            }
        }
    }
}

/// Stop the old container, then create, connect and start the new one.
async fn replace(
    docker: &Docker,
    old_id: &str,
    name: &str,
    plan: CreatePlan,
    stop_timeout: i64,
    new_id: &mut Option<String>,
) -> Result<String> {
    // Stopped before the new one starts: they publish the same ports.
    docker
        .stop_container(old_id, Some(StopContainerOptions { t: stop_timeout }))
        .await
        .or_else(not_modified)
        .context("Failed to stop the old container")?;

    let created = docker
        .create_container(Some(CreateContainerOptions { name, platform: None }), plan.config)
        .await
        .context("Failed to create the new container")?;
    *new_id = Some(created.id.clone());
    for w in &created.warnings {
        tracing::warn!("Auto-deploy: creating {name}: {w}");
    }

    for (network, endpoint) in plan.extra_networks {
        docker
            .connect_network(
                &network,
                ConnectNetworkOptions {
                    container: created.id.clone(),
                    endpoint_config: endpoint,
                },
            )
            .await
            .with_context(|| format!("Failed to connect the new container to {network}"))?;
    }

    docker
        .start_container::<String>(&created.id, None)
        .await
        .context("Failed to start the new container")?;

    // One that dies straight away (a bad command, a missing file) counts
    // as a failed deploy.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let state = docker
        .inspect_container(&created.id, None)
        .await
        .context("Failed to inspect the new container")?
        .state;
    let running = state.as_ref().and_then(|s| s.running).unwrap_or(false);
    let exit_code = state.as_ref().and_then(|s| s.exit_code).unwrap_or(0);
    if !running && exit_code != 0 {
        anyhow::bail!("The new container exited with code {exit_code}");
    }
    Ok(created.id)
}

/// 304 Not Modified: already stopped, or already running.
fn not_modified(e: bollard::errors::Error) -> std::result::Result<(), bollard::errors::Error> {
    match e {
        bollard::errors::Error::DockerResponseServerError { status_code: 304, .. } => Ok(()),
        e => Err(e),
    }
}

/// Remove the new container and put the old one back under its name,
/// running again if it was.
async fn roll_back(docker: &Docker, old_id: &str, name: &str, new_id: Option<&str>, was_running: bool) -> Result<()> {
    if let Some(id) = new_id {
        docker
            .remove_container(
                id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .context("removing the new container")?;
    }
    // An `--rm` container is gone once stopped; nothing to put back.
    docker
        .rename_container(old_id, RenameContainerOptions { name })
        .await
        .context("renaming the old container back")?;
    if was_running {
        docker
            .start_container::<String>(old_id, None)
            .await
            .or_else(not_modified)
            .context("starting the old container")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::{
        ContainerConfig, EndpointIpamConfig, HealthConfig, Mount, MountPoint, MountTypeEnum, NetworkSettings,
        RestartPolicy, RestartPolicyNameEnum,
    };

    const OLD_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn endpoint(aliases: &[&str], ip: &str) -> EndpointSettings {
        EndpointSettings {
            aliases: Some(aliases.iter().map(|s| s.to_string()).collect()),
            ip_address: Some(ip.to_string()),
            gateway: Some("172.18.0.1".into()),
            network_id: Some("netid".into()),
            endpoint_id: Some("epid".into()),
            mac_address: Some("02:42:ac:12:00:02".into()),
            dns_names: Some(vec!["web".into()]),
            ..Default::default()
        }
    }

    fn inspect() -> ContainerInspectResponse {
        ContainerInspectResponse {
            id: Some(OLD_ID.into()),
            name: Some("/web".into()),
            image: Some("sha256:old".into()),
            config: Some(ContainerConfig {
                hostname: Some("0123456789ab".into()),
                image: Some("acme/web:1".into()),
                env: Some(vec![
                    "PATH=/usr/bin".into(),
                    "APP_VERSION=1".into(),
                    "DB_URL=postgres://db".into(),
                ]),
                cmd: Some(vec!["serve".into()]),
                labels: Some(HashMap::from([
                    ("org.opencontainers.image.version".into(), "1".into()),
                    ("team".into(), "payments".into()),
                ])),
                healthcheck: Some(HealthConfig {
                    test: Some(vec![
                        "CMD".into(),
                        "curl".into(),
                        "-f".into(),
                        "http://localhost/health".into(),
                    ]),
                    interval: Some(5_000_000_000),
                    ..Default::default()
                }),
                volumes: Some(HashMap::from([("/var/lib/data".into(), HashMap::new())])),
                ..Default::default()
            }),
            host_config: Some(HostConfig {
                binds: Some(vec!["/srv/conf:/etc/app:ro".into(), "uploads:/uploads".into()]),
                mounts: Some(vec![Mount {
                    target: Some("/cache".into()),
                    source: Some("cache".into()),
                    typ: Some(MountTypeEnum::VOLUME),
                    ..Default::default()
                }]),
                cap_add: Some(vec!["NET_ADMIN".into()]),
                cap_drop: Some(vec!["MKNOD".into()]),
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                    maximum_retry_count: None,
                }),
                extra_hosts: Some(vec!["host.docker.internal:host-gateway".into()]),
                network_mode: Some("backend".into()),
                ..Default::default()
            }),
            mounts: Some(vec![
                MountPoint {
                    typ: Some(MountPointTypeEnum::BIND),
                    source: Some("/srv/conf".into()),
                    destination: Some("/etc/app".into()),
                    rw: Some(false),
                    ..Default::default()
                },
                MountPoint {
                    typ: Some(MountPointTypeEnum::VOLUME),
                    name: Some("uploads".into()),
                    destination: Some("/uploads".into()),
                    rw: Some(true),
                    ..Default::default()
                },
                MountPoint {
                    typ: Some(MountPointTypeEnum::VOLUME),
                    name: Some("cache".into()),
                    destination: Some("/cache".into()),
                    rw: Some(true),
                    ..Default::default()
                },
                MountPoint {
                    typ: Some(MountPointTypeEnum::VOLUME),
                    name: Some("3f9a0c".into()),
                    destination: Some("/var/lib/data".into()),
                    rw: Some(true),
                    ..Default::default()
                },
            ]),
            network_settings: Some(NetworkSettings {
                networks: Some(HashMap::from([
                    (
                        "backend".into(),
                        endpoint(&["web", "api", "0123456789ab"], "172.18.0.2"),
                    ),
                    (
                        "frontend".into(),
                        EndpointSettings {
                            ipam_config: Some(EndpointIpamConfig {
                                ipv4_address: Some("172.19.0.50".into()),
                                ..Default::default()
                            }),
                            ..endpoint(&["web-public"], "172.19.0.50")
                        },
                    ),
                    ("monitoring".into(), endpoint(&[], "172.20.0.9")),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn image() -> ImageConfig {
        ImageConfig {
            env: Some(vec!["PATH=/usr/bin".into(), "APP_VERSION=1".into()]),
            cmd: Some(vec!["serve".into()]),
            labels: Some(HashMap::from([("org.opencontainers.image.version".into(), "1".into())])),
            volumes: Some(HashMap::from([("/var/lib/data".into(), HashMap::new())])),
            ..Default::default()
        }
    }

    fn all_networks(plan: &CreatePlan) -> HashMap<String, EndpointSettings> {
        let mut all: HashMap<String, EndpointSettings> = plan
            .config
            .networking_config
            .as_ref()
            .map(|n| n.endpoints_config.clone())
            .unwrap_or_default();
        all.extend(plan.extra_networks.iter().cloned());
        all
    }

    #[test]
    fn host_config_is_kept_whole() {
        let plan = create_plan(&inspect(), Some(&image()), "acme/web:2").unwrap();
        let hc = plan.config.host_config.as_ref().unwrap();
        assert_eq!(plan.config.image.as_deref(), Some("acme/web:2"));
        assert_eq!(hc.cap_add, Some(vec!["NET_ADMIN".to_string()]));
        assert_eq!(hc.cap_drop, Some(vec!["MKNOD".to_string()]));
        assert_eq!(
            hc.restart_policy.as_ref().and_then(|r| r.name),
            Some(RestartPolicyNameEnum::UNLESS_STOPPED)
        );
        assert_eq!(
            hc.extra_hosts,
            Some(vec!["host.docker.internal:host-gateway".to_string()])
        );
        assert_eq!(hc.mounts.as_ref().unwrap()[0].target.as_deref(), Some("/cache"));
    }

    #[test]
    fn mounts_and_anonymous_volumes_are_kept() {
        let plan = create_plan(&inspect(), Some(&image()), "acme/web:2").unwrap();
        let binds = plan.config.host_config.unwrap().binds.unwrap();
        // The bind and named volume as given, and the image's anonymous
        // volume by its name so its data comes along. `/cache` is a --mount
        // already and isn't added twice.
        assert_eq!(
            binds,
            vec![
                "/srv/conf:/etc/app:ro".to_string(),
                "uploads:/uploads".to_string(),
                "3f9a0c:/var/lib/data".to_string(),
            ]
        );
    }

    #[test]
    fn healthcheck_set_on_the_container_is_kept() {
        let plan = create_plan(&inspect(), Some(&image()), "acme/web:2").unwrap();
        let hc = plan.config.healthcheck.unwrap();
        assert_eq!(hc.test.unwrap()[1], "curl");
        assert_eq!(hc.interval, Some(5_000_000_000));
    }

    #[test]
    fn healthcheck_from_the_old_image_is_left_to_the_new_one() {
        let mut img = image();
        img.healthcheck = inspect().config.unwrap().healthcheck;
        let plan = create_plan(&inspect(), Some(&img), "acme/web:2").unwrap();
        assert_eq!(plan.config.healthcheck, None);
    }

    #[test]
    fn old_image_defaults_are_dropped() {
        let plan = create_plan(&inspect(), Some(&image()), "acme/web:2").unwrap();
        let c = &plan.config;
        assert_eq!(c.env, Some(vec!["DB_URL=postgres://db".to_string()]));
        assert_eq!(c.cmd, None);
        assert_eq!(
            c.labels,
            Some(HashMap::from([("team".to_string(), "payments".to_string())]))
        );
        assert_eq!(c.volumes, Some(HashMap::new()));
        // Docker's default hostname (the old ID) isn't carried over.
        assert_eq!(c.hostname, None);
    }

    #[test]
    fn without_the_old_image_everything_is_kept() {
        let plan = create_plan(&inspect(), None, "acme/web:2").unwrap();
        assert_eq!(plan.config.env.as_ref().map(Vec::len), Some(3));
        assert_eq!(plan.config.cmd, Some(vec!["serve".to_string()]));
    }

    #[test]
    fn a_command_for_a_custom_entrypoint_is_kept() {
        let mut info = inspect();
        info.config.as_mut().unwrap().entrypoint = Some(vec!["/custom".into()]);
        let plan = create_plan(&info, Some(&image()), "acme/web:2").unwrap();
        assert_eq!(plan.config.entrypoint, Some(vec!["/custom".to_string()]));
        assert_eq!(plan.config.cmd, Some(vec!["serve".to_string()]));
    }

    #[test]
    fn every_network_is_kept_with_aliases_and_no_assigned_addresses() {
        let plan = create_plan(&inspect(), Some(&image()), "acme/web:2").unwrap();
        // NetworkMode's network goes in the create call, the others after.
        let first: Vec<_> = plan
            .config
            .networking_config
            .as_ref()
            .unwrap()
            .endpoints_config
            .keys()
            .cloned()
            .collect();
        assert_eq!(first, vec!["backend".to_string()]);
        assert_eq!(plan.extra_networks.len(), 2);

        let nets = all_networks(&plan);
        assert_eq!(nets.len(), 3);
        let backend = &nets["backend"];
        // The old ID isn't an alias of the new container.
        assert_eq!(backend.aliases, Some(vec!["web".to_string(), "api".to_string()]));
        for ep in nets.values() {
            assert_eq!(ep.ip_address, None);
            assert_eq!(ep.gateway, None);
            assert_eq!(ep.mac_address, None);
            assert_eq!(ep.network_id, None);
            assert_eq!(ep.endpoint_id, None);
            assert_eq!(ep.dns_names, None);
        }
        // A fixed address asked for with --ip stays.
        let frontend = &nets["frontend"];
        assert_eq!(frontend.aliases, Some(vec!["web-public".to_string()]));
        assert_eq!(
            frontend.ipam_config.as_ref().and_then(|c| c.ipv4_address.as_deref()),
            Some("172.19.0.50")
        );
        assert_eq!(nets["monitoring"].aliases, None);
    }

    #[test]
    fn default_bridge_takes_no_aliases() {
        let mut info = inspect();
        info.host_config.as_mut().unwrap().network_mode = Some("default".into());
        info.network_settings = Some(NetworkSettings {
            networks: Some(HashMap::from([(
                "bridge".into(),
                endpoint(&["0123456789ab"], "172.17.0.2"),
            )])),
            ..Default::default()
        });
        let plan = create_plan(&info, None, "acme/web:2").unwrap();
        let nets = all_networks(&plan);
        assert_eq!(nets.len(), 1);
        assert_eq!(nets["bridge"].aliases, None);
        assert!(plan.extra_networks.is_empty());
    }

    #[test]
    fn host_network_joins_no_networks() {
        let mut info = inspect();
        info.host_config.as_mut().unwrap().network_mode = Some("host".into());
        let plan = create_plan(&info, None, "acme/web:2").unwrap();
        assert!(plan.config.networking_config.is_none());
        assert!(plan.extra_networks.is_empty());
        assert_eq!(plan.config.host_config.unwrap().network_mode.as_deref(), Some("host"));
    }

    #[test]
    fn a_chosen_hostname_is_kept() {
        let mut info = inspect();
        info.config.as_mut().unwrap().hostname = Some("web01".into());
        let plan = create_plan(&info, None, "acme/web:2").unwrap();
        assert_eq!(plan.config.hostname.as_deref(), Some("web01"));
    }

    #[test]
    fn parked_name_is_the_name_with_a_timestamp() {
        assert_eq!(parked_name("web", 1700000000), "web-orca-old-1700000000");
    }

    fn compose_labels() -> HashMap<String, String> {
        HashMap::from([
            (PROJECT.into(), "shop".into()),
            (SERVICE.into(), "api".into()),
            (WORKING_DIR.into(), "/code/shop".into()),
            (
                CONFIG_FILES.into(),
                "/code/shop/compose.yaml, /code/shop/compose.override.yaml".into(),
            ),
            (ENV_FILES.into(), "/code/shop/.env".into()),
        ])
    }

    #[test]
    fn compose_service_is_read_from_labels() {
        let t = ComposeTarget::from_labels(&compose_labels()).unwrap();
        assert_eq!(
            t,
            ComposeTarget {
                project: "shop".into(),
                service: "api".into(),
                dir: "/code/shop".into(),
                files: vec![
                    "/code/shop/compose.yaml".into(),
                    "/code/shop/compose.override.yaml".into()
                ],
                env_files: vec!["/code/shop/.env".into()],
            }
        );
        // The env file doesn't exist here, so it's left out.
        assert_eq!(
            t.up_args(),
            [
                "-p",
                "shop",
                "-f",
                "/code/shop/compose.yaml",
                "-f",
                "/code/shop/compose.override.yaml",
                "up",
                "-d",
                "--no-deps",
                "api"
            ]
        );
        assert_eq!(&t.pull_args()[6..], ["pull", "--quiet", "api"]);
    }

    #[test]
    fn not_compose_without_its_labels() {
        for missing in [PROJECT, SERVICE, WORKING_DIR, CONFIG_FILES] {
            let mut labels = compose_labels();
            labels.remove(missing);
            assert_eq!(ComposeTarget::from_labels(&labels), None, "without {missing}");
        }
        let mut oneoff = compose_labels();
        oneoff.insert(ONEOFF.into(), "True".into());
        assert_eq!(ComposeTarget::from_labels(&oneoff), None);
        assert_eq!(ComposeTarget::from_labels(&HashMap::new()), None);
    }
}
