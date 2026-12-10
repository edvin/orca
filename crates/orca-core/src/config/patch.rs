//! Changes other processes may make to the config: the body of the daemon's
//! `PATCH /api/v1/config`, and what the CLI and the app write to the file
//! themselves when the daemon isn't running. Only these keys can be set
//! this way; everything else belongs to the daemon's own routes.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{GatewayRoute, GatewayTlsMode, OrcaConfig, RemoteHost};

/// The keys [`ConfigPatch::set`] accepts.
pub const SETTABLE_KEYS: &[&str] = &[
    "gateway.domain",
    "gateway.http_port",
    "gateway.https_port",
    "gateway.tls_mode",
    "gateway.routes",
];

/// A set of config changes, applied all or none.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigPatch {
    /// Values for [`SETTABLE_KEYS`]. A port or mode may also be a string,
    /// as typed on the command line.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub set: BTreeMap<String, Value>,
    /// Remote hosts to add, or change (by id).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub upsert_remote_hosts: Vec<RemoteHostChange>,
    /// Ids of remote hosts to remove.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub remove_remote_hosts: Vec<String>,
}

/// A remote host to add or change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteHostChange {
    pub id: String,
    pub name: String,
    pub url: String,
    /// None keeps the host's token; a new host needs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default = "super::default_true")]
    pub tls_verify: bool,
    /// None keeps the host's tags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

impl ConfigPatch {
    /// One key set to a value.
    pub fn set(key: &str, value: impl Into<Value>) -> Self {
        let mut patch = Self::default();
        patch.set.insert(key.to_string(), value.into());
        patch
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty() && self.upsert_remote_hosts.is_empty() && self.remove_remote_hosts.is_empty()
    }

    /// Apply to `cfg`. On an error (an unknown key, a bad value), `cfg` is
    /// unchanged.
    pub fn apply(&self, cfg: &mut OrcaConfig) -> anyhow::Result<()> {
        let mut next = cfg.gateway.clone();
        for (key, value) in &self.set {
            match key.as_str() {
                "gateway.domain" => next.domain = domain(value)?,
                "gateway.http_port" => next.http_port = port(key, value)?,
                "gateway.https_port" => next.https_port = port(key, value)?,
                "gateway.tls_mode" => next.tls_mode = tls_mode(value)?,
                "gateway.routes" => {
                    next.routes = serde_json::from_value::<Vec<GatewayRoute>>(value.clone())
                        .map_err(|e| anyhow::anyhow!("invalid gateway.routes: {e}"))?;
                }
                _ => anyhow::bail!(
                    "unknown or read-only key: {key} (settable: {})",
                    SETTABLE_KEYS.join(", ")
                ),
            }
        }

        let mut hosts = cfg.remote_hosts.clone();
        for change in &self.upsert_remote_hosts {
            if change.id.trim().is_empty() || change.name.trim().is_empty() || change.url.trim().is_empty() {
                anyhow::bail!("a remote host needs an id, a name and a URL");
            }
            match hosts.iter_mut().find(|h| h.id == change.id) {
                Some(host) => {
                    host.name = change.name.clone();
                    host.url = change.url.clone();
                    if let Some(token) = &change.token {
                        host.token = token.clone();
                    }
                    host.tls_verify = change.tls_verify;
                    if let Some(tags) = &change.tags {
                        host.tags = tags.clone();
                    }
                }
                None => hosts.push(RemoteHost {
                    id: change.id.clone(),
                    name: change.name.clone(),
                    url: change.url.clone(),
                    token: change
                        .token
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("new remote host '{}' needs a token", change.name))?,
                    tls_verify: change.tls_verify,
                    tags: change.tags.clone().unwrap_or_default(),
                }),
            }
        }
        hosts.retain(|h| !self.remove_remote_hosts.contains(&h.id));

        cfg.gateway = next;
        cfg.remote_hosts = hosts;
        Ok(())
    }
}

fn domain(value: &Value) -> anyhow::Result<String> {
    let s = value
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("gateway.domain must be a string"))?
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        anyhow::bail!("invalid gateway.domain: {value}");
    }
    Ok(s)
}

fn port(key: &str, value: &Value) -> anyhow::Result<u16> {
    let n = match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    n.and_then(|n| u16::try_from(n).ok())
        .filter(|&n| n != 0)
        .ok_or_else(|| anyhow::anyhow!("invalid port for {key}: {value}"))
}

fn tls_mode(value: &Value) -> anyhow::Result<GatewayTlsMode> {
    match value.as_str() {
        Some("orca_ca") => Ok(GatewayTlsMode::OrcaCa),
        Some("custom") => Ok(GatewayTlsMode::Custom),
        _ => anyhow::bail!("invalid tls_mode: {value} (expected 'orca_ca' or 'custom')"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sets_allowed_keys_from_strings_or_numbers() {
        let mut cfg = OrcaConfig::default();
        let patch: ConfigPatch = serde_json::from_value(json!({"set": {
            "gateway.domain": "Dev.Test",
            "gateway.http_port": "8080",
            "gateway.https_port": 8443,
            "gateway.tls_mode": "custom",
        }}))
        .unwrap();
        patch.apply(&mut cfg).unwrap();
        assert_eq!(cfg.gateway.domain, "dev.test");
        assert_eq!(cfg.gateway.http_port, 8080);
        assert_eq!(cfg.gateway.https_port, 8443);
        assert_eq!(cfg.gateway.tls_mode, GatewayTlsMode::Custom);
    }

    #[test]
    fn rejects_unknown_keys_and_bad_values_without_changing_anything() {
        let mut cfg = OrcaConfig::default();
        let before = serde_json::to_value(&cfg).unwrap();
        for patch in [
            json!({"set": {"api_token": "x"}}),
            json!({"set": {"gateway.domain": "ok.test", "gateway.http_port": 70000}}),
            json!({"set": {"gateway.domain": "a b"}}),
            json!({"set": {"gateway.tls_mode": "none"}}),
            json!({"upsert_remote_hosts": [{"id": "1", "name": "n", "url": "https://x"}]}),
        ] {
            let patch: ConfigPatch = serde_json::from_value(patch.clone()).unwrap();
            assert!(patch.apply(&mut cfg).is_err(), "{patch:?}");
        }
        assert_eq!(serde_json::to_value(&cfg).unwrap(), before);
        assert!(serde_json::from_value::<ConfigPatch>(json!({"api_token": "x"})).is_err());
    }

    #[test]
    fn remote_hosts_are_added_changed_and_removed() {
        let mut cfg = OrcaConfig::default();
        let add: ConfigPatch = serde_json::from_value(json!({"upsert_remote_hosts": [
            {"id": "1", "name": "Prod", "url": "https://prod:9477", "token": "t1", "tls_verify": true, "tags": ["eu"]},
            {"id": "2", "name": "Stage", "url": "https://stage:9477", "token": "t2"},
        ]}))
        .unwrap();
        add.apply(&mut cfg).unwrap();
        assert_eq!(cfg.remote_hosts.len(), 2);

        // No token or tags: both kept.
        let edit: ConfigPatch = serde_json::from_value(json!({"upsert_remote_hosts": [
            {"id": "1", "name": "Production", "url": "https://prod:9477", "tls_verify": false},
        ]}))
        .unwrap();
        edit.apply(&mut cfg).unwrap();
        let h = &cfg.remote_hosts[0];
        assert_eq!(
            (h.name.as_str(), h.token.as_str(), h.tls_verify),
            ("Production", "t1", false)
        );
        assert_eq!(h.tags, vec!["eu".to_string()]);

        let remove = ConfigPatch {
            remove_remote_hosts: vec!["2".into()],
            ..Default::default()
        };
        remove.apply(&mut cfg).unwrap();
        assert_eq!(cfg.remote_hosts.len(), 1);
    }
}
