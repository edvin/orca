//! Orca's local certificate authority: creating it and serving its certificate.

use std::sync::Arc;

use axum::{Json, Router, response::IntoResponse, routing::get};

use crate::state::AppState;

use super::*;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        // CA
        .route("/ca/certificate", get(ca_certificate))
        .route("/ca/info", get(ca_info))
}

/// Serializes CA-on-first-boot initialization so two concurrent
/// `/ca/certificate` requests cannot each generate a different CA and
/// race the rename, leaving one of them with a cert signed by a key the
/// other winner doesn't have.
static CA_INIT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Returns the CA directory path (~/.config/orca/ca/).
fn ca_dir() -> std::path::PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("orca")
        .join("ca")
}

/// Returns the persistent CA cert and key PEM strings.
/// If the CA does not exist yet, generates a new root CA and saves it to disk.
///
/// Propagates errors instead of panicking so callers (including the
/// unauthenticated `/ca/certificate` endpoint) cannot crash the daemon
/// by putting the config dir in an unwritable state.
pub(super) async fn get_or_create_ca() -> anyhow::Result<(String, String)> {
    let dir = ca_dir();
    let cert_path = dir.join("ca.pem");
    let key_path = dir.join("ca-key.pem");

    // Fast path: both files already exist and are readable. Outside the
    // lock so steady-state reads stay concurrent.
    if cert_path.exists()
        && key_path.exists()
        && let (Ok(cert_pem), Ok(key_pem)) = (std::fs::read_to_string(&cert_path), std::fs::read_to_string(&key_path))
    {
        tracing::info!("Loaded existing CA from {}", dir.display());
        return Ok((cert_pem, key_pem));
    }

    // First-boot path: serialize so two concurrent callers don't each
    // generate a different CA and race the rename.
    let _guard = CA_INIT_LOCK.lock().await;

    // Re-check under the lock — the previous holder may have created
    // both files already.
    if cert_path.exists()
        && key_path.exists()
        && let (Ok(cert_pem), Ok(key_pem)) = (std::fs::read_to_string(&cert_path), std::fs::read_to_string(&key_path))
    {
        tracing::info!("Loaded existing CA from {} (post-lock)", dir.display());
        return Ok((cert_pem, key_pem));
    }

    // Generate a new root CA
    tracing::info!("Generating new Orca root CA in {}", dir.display());
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new())
        .map_err(|e| anyhow::anyhow!("Failed to create CA certificate params: {e}"))?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Orca Desktop CA");
    params
        .distinguished_name
        .push(rcgen::DnType::OrganizationName, "Orca Desktop");
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign, rcgen::KeyUsagePurpose::CrlSign];

    // Validity: 10 years
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now;
    params.not_after = now + time::Duration::days(365 * 10);

    let key_pair = rcgen::KeyPair::generate().map_err(|e| anyhow::anyhow!("Failed to generate CA key pair: {e}"))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| anyhow::anyhow!("Failed to generate CA certificate: {e}"))?;

    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();

    // Save to disk. Write key first, then cert, using `create_new` on
    // temp siblings + atomic rename so a second writer can't silently
    // clobber an already-written file from a racing generator.
    std::fs::create_dir_all(&dir).map_err(|e| anyhow::anyhow!("Failed to create CA directory: {e}"))?;

    let key_tmp = dir.join("ca-key.pem.tmp");
    let cert_tmp = dir.join("ca.pem.tmp");
    // Clean up stragglers from a prior crashed generator.
    let _ = std::fs::remove_file(&key_tmp);
    let _ = std::fs::remove_file(&cert_tmp);

    // Key first, with a narrow perms mode where the platform allows it.
    {
        use std::io::Write as _;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&key_tmp)
            .map_err(|e| anyhow::anyhow!("Failed to create CA key temp: {e}"))?;
        f.write_all(key_pem.as_bytes())
            .map_err(|e| anyhow::anyhow!("Failed to write CA key temp: {e}"))?;
        f.sync_all().ok();
    }
    std::fs::rename(&key_tmp, &key_path).map_err(|e| {
        let _ = std::fs::remove_file(&key_tmp);
        anyhow::anyhow!("Failed to install CA key: {e}")
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
    }

    // Then cert.
    {
        use std::io::Write as _;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        let mut f = opts
            .open(&cert_tmp)
            .map_err(|e| anyhow::anyhow!("Failed to create CA cert temp: {e}"))?;
        f.write_all(cert_pem.as_bytes())
            .map_err(|e| anyhow::anyhow!("Failed to write CA cert temp: {e}"))?;
        f.sync_all().ok();
    }
    std::fs::rename(&cert_tmp, &cert_path).map_err(|e| {
        let _ = std::fs::remove_file(&cert_tmp);
        anyhow::anyhow!("Failed to install CA cert: {e}")
    })?;

    tracing::info!("Saved new CA certificate to {}", cert_path.display());
    Ok((cert_pem, key_pem))
}

// --- CA Certificate ---

/// GET /ca/certificate — returns the CA certificate PEM (no auth required).
///
/// Returns a proper 500 response on failure instead of panicking the
/// whole daemon — an attacker who can reach this unauthed endpoint must
/// not be able to crash the process by putting the config dir in an
/// unwritable state.
async fn ca_certificate() -> Result<impl IntoResponse, ApiError> {
    let (cert_pem, _) = get_or_create_ca().await?;
    Ok((
        [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        cert_pem,
    ))
}

/// GET /ca/info — returns CA info as JSON (auth required).
async fn ca_info() -> Result<impl IntoResponse, ApiError> {
    let (cert_pem, _) = get_or_create_ca().await?;

    let (_, pem) = x509_parser::pem::parse_x509_pem(cert_pem.as_bytes())
        .map_err(|e| anyhow::anyhow!("Failed to parse CA certificate: {e}"))?;
    let x509 = pem
        .parse_x509()
        .map_err(|e| anyhow::anyhow!("Failed to parse CA certificate: {e}"))?;

    let subject = x509.subject().to_string();
    let expires = x509.validity().not_after.to_string();

    use sha2::Digest;
    let fingerprint_hex = sha2::Sha256::digest(&pem.contents)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":");

    Ok(Json(serde_json::json!({
        "installed": true,
        "subject": subject,
        "expires": expires,
        "fingerprint": fingerprint_hex,
    })))
}
