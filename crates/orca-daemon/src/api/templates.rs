//! App templates: the catalog, user templates and deploying one, with its generated values.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use orca_core::compose::ComposeRunner;
use orca_core::runtime::ContainerRuntime;
use serde::Deserialize;

use crate::state::AppState;

use super::ca::get_or_create_ca;
use super::stacks::{
    auto_register_gateway_routes, auto_register_stack_links, compose_ok, parse_orca_yaml_gateway_routes,
    parse_orca_yaml_links, stacks_base_dir, validate_stack_name,
};
use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // Templates
        .route("/templates", get(list_templates))
        .route("/templates/refresh", post(refresh_templates))
        .route("/templates/user", post(save_user_template).delete(delete_user_template))
        .route("/templates/{id}/deploy", post(deploy_template))
}

// --- Templates ---

async fn list_templates() -> Json<Vec<orca_core::templates::AppTemplate>> {
    // Trigger community template fetch (cached for 1 hour)
    let _ = orca_backend_common::templates::fetch_community_templates().await;
    Json(orca_backend_common::templates::all_templates().await)
}

/// Force-refresh the community template catalog (ignores cache).
async fn refresh_templates() -> Result<impl IntoResponse, ApiError> {
    orca_backend_common::templates::invalidate_cache().await;
    let _ = orca_backend_common::templates::fetch_community_templates().await;
    let templates = orca_backend_common::templates::all_templates().await;
    Ok(Json(serde_json::json!({ "count": templates.len() })))
}

async fn save_user_template(
    Json(template): Json<orca_core::templates::AppTemplate>,
) -> Result<impl IntoResponse, ApiError> {
    let mut user_templates = orca_backend_common::templates::load_user_templates().await;
    // Update existing or add new
    if let Some(existing) = user_templates.iter_mut().find(|t| t.id == template.id) {
        *existing = template;
    } else {
        let mut t = template;
        t.is_builtin = false;
        user_templates.push(t);
    }
    orca_backend_common::templates::save_user_templates(&user_templates).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct DeleteTemplateParams {
    id: String,
}

async fn delete_user_template(Query(params): Query<DeleteTemplateParams>) -> Result<impl IntoResponse, ApiError> {
    let mut user_templates = orca_backend_common::templates::load_user_templates().await;
    let before = user_templates.len();
    user_templates.retain(|t| t.id != params.id);
    if user_templates.len() == before {
        return Err(anyhow::anyhow!("User template '{}' not found", params.id).into());
    }
    orca_backend_common::templates::save_user_templates(&user_templates).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize, Default)]
pub(crate) struct DeployTemplateOverrides {
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    ports: Option<Vec<String>>,
    #[serde(default)]
    env: Option<Vec<String>>,
    #[serde(default)]
    volumes: Option<Vec<String>>,
    /// Optional compose YAML override (for compose templates).
    #[serde(default)]
    compose_yaml: Option<String>,
    /// User-provided values for GeneratedValue::UserInput fields, keyed by env var or file path.
    #[serde(default)]
    user_inputs: Option<HashMap<String, String>>,
}

/// Generate a random alphanumeric password using the OS CSPRNG. Used for
/// compose template deployments, so must be cryptographically strong —
/// these values become database/session/API secrets.
fn generate_password(len: usize) -> String {
    use rand::Rng;
    use rand::distributions::Alphanumeric;
    rand::rngs::OsRng
        .sample_iter(&Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}

/// Generate cryptographically random bytes via the OS CSPRNG.
fn generate_random_bytes(len: usize) -> Vec<u8> {
    use rand::RngCore;
    let mut buf = vec![0u8; len];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    buf
}

/// Generate a random hex string of the given byte length.
/// A random hex string of `len` characters (`len / 2` bytes, rounded up).
fn generate_random_hex(len: usize) -> String {
    let bytes = generate_random_bytes(len.div_ceil(2));
    let mut hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    hex.truncate(len);
    hex
}

/// Generate a random base64 string of the given byte length.
fn generate_random_base64(byte_len: usize) -> String {
    use base64::Engine;
    let bytes = generate_random_bytes(byte_len);
    base64::engine::general_purpose::STANDARD.encode(&bytes)
}

/// Detect LAN IP address using the UDP socket trick.
fn detect_lan_ip() -> String {
    match std::net::UdpSocket::bind("0.0.0.0:0") {
        Ok(socket) => {
            if socket.connect("8.8.8.8:80").is_ok()
                && let Ok(addr) = socket.local_addr()
            {
                return addr.ip().to_string();
            }
            "127.0.0.1".to_string()
        }
        Err(_) => "127.0.0.1".to_string(),
    }
}

/// A cached certificate + private key pair, generated once per deploy.
struct CachedCertKeyPair {
    cert_pem: String,
    key_pem: String,
}

/// Generate (or retrieve from cache) a leaf certificate signed by the Orca CA.
/// The certificate uses `subject` as the CN (defaults to "localhost").
async fn get_or_generate_cert_key_pair<'a>(
    subject: Option<&str>,
    cache: &'a mut Option<CachedCertKeyPair>,
) -> anyhow::Result<&'a CachedCertKeyPair> {
    if cache.is_none() {
        let cn = subject.unwrap_or("localhost");

        // Load the CA — propagate any error so callers can surface a 500
        // instead of panicking the daemon.
        let (ca_cert_pem, ca_key_pem) = get_or_create_ca().await?;
        let ca_key =
            rcgen::KeyPair::from_pem(&ca_key_pem).map_err(|e| anyhow::anyhow!("Failed to parse CA key: {e}"))?;
        let ca_params = rcgen::CertificateParams::from_ca_cert_pem(&ca_cert_pem)
            .map_err(|e| anyhow::anyhow!("Failed to parse CA certificate: {e}"))?;
        let ca_cert = ca_params
            .self_signed(&ca_key)
            .map_err(|e| anyhow::anyhow!("Failed to reconstruct CA certificate: {e}"))?;

        // Build SANs: CN value + "localhost" + "127.0.0.1" (deduplicated)
        let mut san_dns: Vec<String> = vec![cn.to_string()];
        if cn != "localhost" {
            san_dns.push("localhost".to_string());
        }
        let include_loopback = cn != "127.0.0.1";

        let mut san_types: Vec<rcgen::SanType> = san_dns
            .iter()
            .map(|s| rcgen::SanType::DnsName(s.clone().try_into().unwrap()))
            .collect();
        if include_loopback {
            san_types.push(rcgen::SanType::IpAddress(std::net::IpAddr::V4(
                std::net::Ipv4Addr::new(127, 0, 0, 1),
            )));
        }

        let mut params = rcgen::CertificateParams::new(Vec::<String>::new())
            .map_err(|e| anyhow::anyhow!("Failed to create leaf certificate params: {e}"))?;
        params.distinguished_name.push(rcgen::DnType::CommonName, cn);
        params.subject_alt_names = san_types;

        // Validity: 1 year
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now;
        params.not_after = now + time::Duration::days(365);

        let leaf_key =
            rcgen::KeyPair::generate().map_err(|e| anyhow::anyhow!("Failed to generate leaf key pair: {e}"))?;
        let leaf_cert = params
            .signed_by(&leaf_key, &ca_cert, &ca_key)
            .map_err(|e| anyhow::anyhow!("Failed to sign leaf certificate with CA: {e}"))?;

        let cert_pem = leaf_cert.pem();
        let key_pem = leaf_key.serialize_pem();

        tracing::info!("Generated CA-signed certificate for CN={cn}");

        *cache = Some(CachedCertKeyPair { cert_pem, key_pem });
    }
    Ok(cache.as_ref().expect("cache just populated"))
}

/// One `KEY=value` line of a generated `.env`. A newline in the value
/// would add lines of its own (`"abc\nADMIN_PASSWORD=x"` sets a second
/// variable), so it's refused, like the other `.env` writers do.
fn env_line(key: &str, value: &str) -> anyhow::Result<String> {
    let valid_key = key.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid_key {
        anyhow::bail!("generated_env key '{key}' is not a valid variable name");
    }
    if value.contains('\n') || value.contains('\r') {
        anyhow::bail!("value for '{key}' must not contain line breaks");
    }
    Ok(format!("{key}={value}"))
}

/// Mode of a generated secret file, which a template mounts into a container.
/// On Linux 640: an image that runs as some UID with GID 0 (Bitnami,
/// Keycloak, Grafana, anything built for OpenShift) reads it through the
/// group, which is the user's private group on the host (rootless Docker maps
/// container GID 0 to it). On macOS new files get the group `staff`, which
/// holds every user, and containers read mounted files whatever the mode, so
/// 600 there.
#[cfg(target_os = "linux")]
const SECRET_FILE_MODE: u32 = 0o640;
#[cfg(not(target_os = "linux"))]
#[allow(dead_code)] // only Unix applies it
const SECRET_FILE_MODE: u32 = 0o600;

/// Write a generated key or password with `SECRET_FILE_MODE`, narrowing a
/// file that was already there.
fn write_secret_file(path: &std::path::Path, content: &str) -> anyhow::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(SECRET_FILE_MODE);
    }
    let mut file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(SECRET_FILE_MODE))?;
    }
    file.write_all(content.as_bytes())?;
    Ok(())
}

/// Whether a generated value is a secret: a key, a random value or an
/// input marked secret. Certificates and addresses are not.
fn is_secret_value(value: &orca_core::templates::GeneratedValue) -> bool {
    use orca_core::templates::GeneratedValue;
    match value {
        GeneratedValue::RandomHex { .. } | GeneratedValue::RandomBase64 { .. } | GeneratedValue::SelfSignedKey => true,
        GeneratedValue::UserInput { secret, .. } => *secret,
        GeneratedValue::LanIp | GeneratedValue::SelfSignedCert { .. } => false,
    }
}

/// Resolve a GeneratedValue to a string, using user_inputs for UserInput variants.
/// `cert_cache` is used to ensure SelfSignedCert and SelfSignedKey produce a matching pair.
async fn resolve_generated_value(
    key: &str,
    value: &orca_core::templates::GeneratedValue,
    user_inputs: &HashMap<String, String>,
    cert_cache: &mut Option<CachedCertKeyPair>,
) -> Option<String> {
    use orca_core::templates::GeneratedValue;
    // Clamp generated-secret sizes. No legitimate template asks for more
    // than a few KiB; anything larger either hogs entropy or is a
    // misconfiguration / hostile input.
    const MAX_GEN_LEN: usize = 4096;
    match value {
        GeneratedValue::RandomHex { length } => Some(generate_random_hex(length.unwrap_or(32).min(MAX_GEN_LEN))),
        GeneratedValue::RandomBase64 { length } => Some(generate_random_base64(length.unwrap_or(32).min(MAX_GEN_LEN))),
        GeneratedValue::LanIp => Some(detect_lan_ip()),
        GeneratedValue::UserInput { .. } => user_inputs.get(key).cloned().or_else(|| {
            tracing::warn!("No user input provided for key '{key}', using empty string");
            Some(String::new())
        }),
        GeneratedValue::SelfSignedCert { subject } => {
            match get_or_generate_cert_key_pair(subject.as_deref(), cert_cache).await {
                Ok(pair) => Some(pair.cert_pem.clone()),
                Err(e) => {
                    tracing::warn!("Self-signed cert generation failed: {e}");
                    None
                }
            }
        }
        GeneratedValue::SelfSignedKey => match get_or_generate_cert_key_pair(None, cert_cache).await {
            Ok(pair) => Some(pair.key_pem.clone()),
            Err(e) => {
                tracing::warn!("Self-signed key generation failed: {e}");
                None
            }
        },
    }
}

async fn deploy_template(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(overrides): Json<DeployTemplateOverrides>,
) -> Result<impl IntoResponse, ApiError> {
    Ok((StatusCode::CREATED, Json(deploy(state, &id, overrides).await?)))
}

/// Deploy a template: a compose stack when it has `compose_yaml`, else a
/// single container (pulling its image first). Shared by the HTTP route the
/// catalog uses and the agent's `deploy_template` tool.
pub(crate) async fn deploy(
    state: Arc<AppState>,
    id: &str,
    overrides: DeployTemplateOverrides,
) -> Result<serde_json::Value, ApiError> {
    let templates = orca_backend_common::templates::all_templates().await;
    let template = templates
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| anyhow::anyhow!("Template '{}' not found", id))?;

    // Check if this is a compose template
    let compose_yaml = overrides.compose_yaml.or_else(|| template.compose_yaml.clone());

    if let Some(yaml) = compose_yaml {
        // --- Compose stack deploy path ---
        let stack_name = overrides.name.unwrap_or_else(|| template.id.clone());
        // Validate the name and verify containment so an attacker-controlled
        // name can't escape the stacks directory via `..` or an absolute
        // path.
        validate_stack_name(&stack_name)?;
        let base = stacks_base_dir();
        let stack_dir = base.join(&stack_name);
        if !stack_dir.starts_with(&base) {
            return Err(anyhow::anyhow!("Refusing to deploy outside stacks directory").into());
        }
        std::fs::create_dir_all(&stack_dir).map_err(|e| anyhow::anyhow!("Failed to create stack directory: {e}"))?;

        // Reject any `rel_path` in generated_files that would escape the
        // stack directory — they're also joined with stack_dir below.
        if let Some(ref gen_files) = template.generated_files {
            for rel_path in gen_files.keys() {
                if rel_path.contains("..") || std::path::Path::new(rel_path).is_absolute() {
                    return Err(anyhow::anyhow!("generated_files path '{rel_path}' is invalid").into());
                }
            }
        }

        // Replace all occurrences of "changeme" with generated passwords.
        // Each unique password placeholder gets a distinct generated value per service context,
        // but for simplicity we use one password per stack.
        let password = generate_password(24);
        let final_yaml = yaml.replace("changeme", &password);

        let compose_path = stack_dir.join("docker-compose.yml");
        std::fs::write(&compose_path, &final_yaml)
            .map_err(|e| anyhow::anyhow!("Failed to write docker-compose.yml: {e}"))?;

        let user_inputs = overrides.user_inputs.unwrap_or_default();
        let mut cert_cache: Option<CachedCertKeyPair> = None;

        // Process generated_env: resolve values and write .env file
        if let Some(ref gen_env) = template.generated_env {
            let mut env_lines = Vec::new();
            for (key, gen_value) in gen_env {
                if let Some(resolved) = resolve_generated_value(key, gen_value, &user_inputs, &mut cert_cache).await {
                    env_lines.push(env_line(key, &resolved)?);
                }
            }
            if !env_lines.is_empty() {
                env_lines.sort(); // deterministic ordering
                let env_content = env_lines.join("\n") + "\n";
                let env_path = stack_dir.join(".env");
                // Generated passwords: readable by the owner only.
                crate::workspace::write_private(&env_path, &env_content)
                    .map_err(|e| anyhow::anyhow!("Failed to write .env file: {e}"))?;
                tracing::info!("Wrote {} env vars to {}", env_lines.len(), env_path.display());
            }
        }

        // Process generated_files: resolve values and write files
        if let Some(ref gen_files) = template.generated_files {
            for (rel_path, gen_value) in gen_files {
                if let Some(resolved) =
                    resolve_generated_value(rel_path, gen_value, &user_inputs, &mut cert_cache).await
                {
                    let file_path = stack_dir.join(rel_path);
                    if let Some(parent) = file_path.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| anyhow::anyhow!("Failed to create directory for '{}': {e}", rel_path))?;
                    }
                    // Keys and passwords: see `write_secret_file`. A
                    // certificate stays readable: a container may read the
                    // mounted file as another user.
                    if is_secret_value(gen_value) {
                        write_secret_file(&file_path, &resolved)
                    } else {
                        std::fs::write(&file_path, &resolved).map_err(Into::into)
                    }
                    .map_err(|e| anyhow::anyhow!("Failed to write generated file '{}': {e}", rel_path))?;
                    tracing::info!("Wrote generated file: {}", file_path.display());
                }
            }
        }

        let dir_str = stack_dir.to_string_lossy().to_string();
        let output = state
            .rt()
            .await
            .compose_up(&dir_str, None)
            .await
            .map_err(|e| anyhow::anyhow!("Compose deploy failed: {e}"))?;
        compose_ok(&format!("Starting {stack_name}"), &output)?;

        // Auto-register gateway routes from template or orca.yaml
        let gateway_routes = template
            .gateway_routes
            .clone()
            .or_else(|| parse_orca_yaml_gateway_routes(&stack_dir));
        let registered_routes = if let Some(routes) = gateway_routes {
            auto_register_gateway_routes(&state, &stack_name, &routes).await
        } else {
            Vec::new()
        };

        // Auto-register environment links from template or orca.yaml
        let link_groups = template
            .links
            .clone()
            .map(|tpl_links| {
                tpl_links
                    .into_iter()
                    .map(|tl| orca_core::config::StackLinkGroup {
                        stack: stack_name.clone(),
                        group: tl.group,
                        links: tl.links,
                    })
                    .collect::<Vec<_>>()
            })
            .or_else(|| parse_orca_yaml_links(&stack_dir));
        if let Some(groups) = link_groups {
            auto_register_stack_links(&state, &stack_dir, &groups).await;
        }

        return Ok(serde_json::json!({
                "stack": stack_name,
                "compose": true,
                "working_dir": dir_str,
                "notes": template.notes,
                "setup_guide": template.setup_guide,
                "gateway_routes": registered_routes,
                "output": {
                    "stdout": output.stdout,
                    "stderr": output.stderr,
                    "exit_code": output.exit_code,
                },
        }));
    }

    // --- Single container deploy path ---
    use orca_core::runtime::ContainerCreateOpts;

    let container_name = overrides.name.unwrap_or_else(|| template.id.clone());

    let ports_str = overrides.ports.unwrap_or_else(|| template.default_ports.clone());
    let ports: Vec<orca_core::runtime::PortMapping> = ports_str
        .iter()
        .filter_map(|s| {
            let parts: Vec<&str> = s.split(':').collect();
            if parts.len() == 2 {
                Some(orca_core::runtime::PortMapping {
                    host_ip: None,
                    host_port: parts[0].parse().ok()?,
                    container_port: parts[1].parse().ok()?,
                    protocol: "tcp".to_string(),
                })
            } else {
                None
            }
        })
        .collect();

    let env_list = overrides.env.unwrap_or_else(|| template.default_env.clone());
    let env: std::collections::HashMap<String, String> = env_list
        .iter()
        .filter_map(|s| {
            let mut parts = s.splitn(2, '=');
            let key = parts.next()?.to_string();
            let val = parts.next().unwrap_or("").to_string();
            Some((key, val))
        })
        .collect();

    let vol_list = overrides.volumes.unwrap_or_else(|| template.default_volumes.clone());
    let volumes: Vec<orca_core::runtime::VolumeMount> = vol_list
        .iter()
        .filter_map(|s| {
            let parts: Vec<&str> = s.splitn(2, ':').collect();
            if parts.len() == 2 {
                Some(orca_core::runtime::VolumeMount {
                    source: parts[0].to_string(),
                    target: parts[1].to_string(),
                    read_only: false,
                })
            } else {
                None
            }
        })
        .collect();

    let opts = ContainerCreateOpts {
        image: template.image.clone(),
        name: Some(container_name.clone()),
        command: vec![],
        env,
        ports,
        volumes,
        labels: std::collections::HashMap::new(),
        restart_policy: Some(template.restart_policy.clone()),
        network: None,
        detach: true,
        entrypoint: None,
        remove_on_exit: false,
        cpu_limit: None,
        memory_limit: None,
        memory_swap: None,
        gpu: false,
        user: None,
        extra_hosts: vec![],
    };

    // Pull the image if not already available
    ensure_image(&state, &template.image).await?;

    let container_id = state.rt().await.create_container(opts).await?;

    // Start the container
    state.rt().await.start_container(&container_id).await?;

    Ok(serde_json::json!({
        "id": container_id,
        "name": container_name,
        "notes": template.notes,
    }))
}

#[cfg(test)]
mod overrides_tests {
    use super::DeployTemplateOverrides;

    #[test]
    fn agent_arguments_parse_as_overrides() {
        // The agent tool passes its arguments as they come, `id` included.
        let o: DeployTemplateOverrides = serde_json::from_value(serde_json::json!({
            "id": "wordpress-mysql",
            "name": "blog",
            "ports": ["8081:80"],
            "env": ["A=b"],
        }))
        .unwrap();
        assert_eq!(o.name.as_deref(), Some("blog"));
        assert_eq!(o.ports, Some(vec!["8081:80".to_string()]));
        assert!(o.compose_yaml.is_none());
        let empty: DeployTemplateOverrides = serde_json::from_value(serde_json::json!({ "id": "redis" })).unwrap();
        assert!(empty.name.is_none());
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;
    use orca_core::templates::GeneratedValue;

    #[test]
    fn env_line_refuses_line_breaks() {
        assert_eq!(env_line("API_KEY", "abc").unwrap(), "API_KEY=abc");
        assert!(env_line("API_KEY", "abc\nADMIN_PASSWORD=x").is_err());
        assert!(env_line("API_KEY", "abc\rX=y").is_err());
    }

    #[test]
    fn env_line_refuses_bad_keys() {
        assert!(env_line("_OK_1", "v").is_ok());
        for bad in ["", "1ABC", "A-B", "A B", "A=B", "A\nB"] {
            assert!(env_line(bad, "v").is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn secret_files_get_the_platform_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.pem");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_secret_file(&path, "new").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, if cfg!(target_os = "linux") { 0o640 } else { 0o600 });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    #[test]
    fn secret_values() {
        assert!(is_secret_value(&GeneratedValue::SelfSignedKey));
        assert!(is_secret_value(&GeneratedValue::RandomHex { length: None }));
        assert!(!is_secret_value(&GeneratedValue::SelfSignedCert { subject: None }));
        assert!(!is_secret_value(&GeneratedValue::LanIp));
    }
}
