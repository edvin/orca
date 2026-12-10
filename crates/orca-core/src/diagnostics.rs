//! Orca's support bundle: one zip with what someone helping needs to see,
//! secrets taken out. The daemon makes it (`GET /api/v1/system/diagnostics`,
//! for `orca diagnose` and System Health's "Save diagnostics…"), adding the
//! engine, the containers and the workspace; without a daemon the CLI and
//! the app make it from what they can read here.
//!
//! The logs and the facts about the machine come from [`crate::vm_boot`],
//! the same as "Open what Orca knows".

use std::collections::BTreeSet;
use std::io::Write;

use serde_json::Value;

use crate::vm_boot;

/// What replaces a secret.
pub const REDACTED: &str = "[redacted]";

/// One file in the bundle.
struct Entry {
    name: String,
    what: String,
    data: String,
}

/// A support bundle being put together.
#[derive(Default)]
pub struct Bundle {
    entries: Vec<Entry>,
    notes: Vec<String>,
    /// Secret values taken out of JSON, to take out of the other files too.
    secrets: BTreeSet<String>,
    /// `file: path` of each value taken out.
    redacted: Vec<String>,
}

impl Bundle {
    pub fn new() -> Self {
        Self::default()
    }

    /// A text file, as is (secrets found elsewhere are still taken out of
    /// it when the zip is made).
    pub fn add_text(&mut self, name: &str, what: &str, text: impl Into<String>) {
        self.entries.push(Entry {
            name: name.to_string(),
            what: what.to_string(),
            data: text.into(),
        });
    }

    /// A JSON file, with secrets redacted (see [`redact`]) and images left out.
    pub fn add_json(&mut self, name: &str, what: &str, value: &Value) {
        let mut value = value.clone();
        let r = redact(&mut value);
        self.secrets.extend(r.secrets);
        self.redacted
            .extend(r.paths.into_iter().map(|p| format!("{name}: {p}")));
        strip_images(&mut value);
        let text = serde_json::to_string_pretty(&value).unwrap_or_default();
        self.add_text(name, what, text);
    }

    /// A line for the README's notes: what's missing and why.
    pub fn note(&mut self, text: impl Into<String>) {
        self.notes.push(text.into());
    }

    /// What can be read on this machine without the daemon: Orca's config
    /// (redacted), the daemon's logs, the VM's (Lima or WSL) logs and state,
    /// the OS and free space. Blocking: it runs `limactl`, `wsl.exe`, `df`.
    pub fn gather_local(&mut self, client: &str) {
        let config_path = crate::config::OrcaConfig::config_path();
        match std::fs::read_to_string(&config_path) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(v) => self.add_json("config.json", "Orca's settings, secrets redacted", &v),
                Err(e) => self.note(format!(
                    "config.json was left out: {} isn't valid JSON ({e}).",
                    config_path.display()
                )),
            },
            Err(e) => self.note(format!("No config.json: {} ({e}).", config_path.display())),
        }
        let logs = vm_boot::gather_logs();
        if !logs.iter().any(|l| l.name == "daemon.log") {
            self.note(format!("No daemon log in {}.", vm_boot::config_dir().display()));
        }
        for log in logs {
            self.add_text(&log.name, &log.what, log.text);
        }
        let facts: String = vm_boot::gather_facts(client)
            .into_iter()
            .map(|(title, body)| format!("## {title}\n\n{body}\n\n"))
            .collect();
        self.add_text(
            "system.txt",
            "The machine: OS, free space, the VM (limactl list, or wsl -l -v), Orca's processes, the VM's disk",
            facts,
        );
    }

    /// The zip: README.txt first, then the files in the order added, every
    /// secret found taken out of all of them.
    pub fn into_zip(mut self, made_by: &str) -> Vec<u8> {
        // Short values would match ordinary words.
        let secrets: Vec<&String> = self.secrets.iter().filter(|s| s.len() >= 6).collect();
        let mut scrubbed_in = Vec::new();
        for e in &mut self.entries {
            let mut text = scrub_url_credentials(&e.data);
            for s in &secrets {
                if text.contains(s.as_str()) {
                    text = text.replace(s.as_str(), REDACTED);
                    if !scrubbed_in.contains(&e.name) {
                        scrubbed_in.push(e.name.clone());
                    }
                }
            }
            e.data = text;
        }
        let readme = self.readme(made_by, &scrubbed_in);
        let mut zip = ZipWriter::new();
        zip.add("README.txt", readme.as_bytes());
        for e in &self.entries {
            zip.add(&e.name, e.data.as_bytes());
        }
        zip.finish()
    }

    fn readme(&self, made_by: &str, scrubbed_in: &[String]) -> String {
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC");
        let mut s = format!(
            "Orca diagnostics\n================\n\nMade {now} by {made_by}.\n\n\
Check the files before you send them on: logs and lists name your projects, folders, \
containers and images.\n\nWhat's inside\n-------------\n\n- README.txt: this file\n"
        );
        for e in &self.entries {
            s.push_str(&format!("- {}: {}\n", e.name, e.what));
        }
        s.push_str(
            "\nWhat was redacted\n-----------------\n\n\
- In the JSON files (config.json, the workspace, the containers): the value of every field \
whose name contains token, password, secret or credential; of fields named *key* that hold \
key material (API keys, private keys); every private key (PEM), whatever its field; and the \
passwords of the database users Orca made (databases.users).\n\
- Containers: their environment variables, commands and labels other than compose's.\n\
- Icons and logos (images) were left out.\n\
- Any redacted value found in another file (a log) was replaced there too, and so was the \
user:password of any URL (proxies, registries).\n",
        );
        if self.redacted.is_empty() {
            s.push_str("\nNo secrets were found in the JSON files.\n");
        } else {
            s.push_str("\nRedacted here:\n");
            for r in &self.redacted {
                s.push_str(&format!("- {r}\n"));
            }
        }
        if !scrubbed_in.is_empty() {
            s.push_str(&format!(
                "\nRedacted values were also found, and replaced, in: {}\n",
                scrubbed_in.join(", ")
            ));
        }
        if !self.notes.is_empty() {
            s.push_str("\nNotes\n-----\n\n");
            for n in &self.notes {
                s.push_str(&format!("- {n}\n"));
            }
        }
        s
    }
}

/// The bundle without the daemon (it didn't answer: `reason`): what can be
/// read on this machine. Blocking.
pub fn local_zip(made_by: &str, reason: &str) -> Vec<u8> {
    let mut b = Bundle::new();
    b.note(format!(
        "Orca's daemon wasn't reachable ({reason}), so this bundle has only what could be read on \
this machine: no engine info, containers, System Health or workspace."
    ));
    b.gather_local(made_by);
    b.add_text(
        "versions.txt",
        "Versions: who made this, Orca's daemon, the engine, the OS",
        versions_text(
            made_by,
            &format!("not reachable ({reason})"),
            "unknown (the daemon wasn't reachable)",
        ),
    );
    b.into_zip(made_by)
}

/// The versions file: who made the bundle, the daemon, the engine, the OS.
pub fn versions_text(made_by: &str, daemon: &str, engine: &str) -> String {
    format!(
        "Made by: {made_by}\nOrca daemon: {daemon}\nEngine: {engine}\n\nOperating system:\n{}\n",
        vm_boot::os_version()
    )
}

/// The default name of the bundle: `orca-diagnose-2026-12-10-153012.zip`.
pub fn file_name() -> String {
    format!("orca-diagnose-{}.zip", chrono::Local::now().format("%Y-%m-%d-%H%M%S"))
}

/// What [`redact`] took out.
#[derive(Debug, Default)]
pub struct Redaction {
    /// Where, as `a.b[0].c`.
    pub paths: Vec<String>,
    /// The values, to find them in other files too.
    pub secrets: Vec<String>,
}

/// Replace secrets in `value`, at any depth, with [`REDACTED`]:
/// - every string under a field whose name contains `token`, `password`,
///   `passwd`, `secret`, `credential` or is `auth`, including strings
///   nested in objects and arrays under it;
/// - under a field whose name contains `key`: strings that are key
///   material (see [`is_key_material`]), so a project's `key: billing` or a
///   path stays;
/// - every private key (PEM) wherever it is;
/// - the passwords of Orca's database users (`databases.users`, keyed by
///   server and user name, so no field name says it).
///
/// Numbers, booleans and nulls stay: `token_expires: 0` gives nothing away.
pub fn redact(value: &mut Value) -> Redaction {
    let mut r = Redaction::default();
    walk(value, "", Mode::Look, &mut r);
    r
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// Not under a secret field.
    Look,
    /// Under a field whose strings are all secret.
    All,
    /// Under a `*key*` field: key material only.
    Material,
}

fn walk(value: &mut Value, path: &str, mode: Mode, r: &mut Redaction) {
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let child = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                let mode = match mode {
                    Mode::All => Mode::All,
                    _ => match field_kind(k) {
                        Mode::Look if child == "databases.users" => Mode::All,
                        Mode::Look => mode,
                        m => m,
                    },
                };
                walk(v, &child, mode, r);
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter_mut().enumerate() {
                walk(v, &format!("{path}[{i}]"), mode, r);
            }
        }
        Value::String(s) => {
            let secret = match mode {
                Mode::All => !s.is_empty(),
                Mode::Material => is_key_material(s),
                Mode::Look => is_private_key(s),
            };
            if secret {
                r.paths.push(path.to_string());
                r.secrets.push(std::mem::take(s));
                // Base64 of a password (registries' `password_b64`): the
                // password itself could be in a log.
                if path.ends_with("_b64")
                    && let Some(decoded) = r.secrets.last().and_then(|b| decode_b64(b))
                {
                    r.secrets.push(decoded);
                }
                *s = REDACTED.to_string();
            }
        }
        _ => {}
    }
}

/// What a field's name says about its strings.
fn field_kind(name: &str) -> Mode {
    let n = name.to_ascii_lowercase();
    if ["token", "password", "passwd", "secret", "credential"]
        .iter()
        .any(|w| n.contains(w))
        || n == "auth"
        || ["api_key", "apikey", "private_key", "access_key"]
            .iter()
            .any(|w| n.contains(w))
    {
        Mode::All
    } else if n.contains("key") {
        Mode::Material
    } else {
        Mode::Look
    }
}

/// A private key, or what an API key or token looks like: no spaces, letters
/// and digits, and a run of at least 16 of them. A name such as
/// `customer-portal-frontend` (words) or a path isn't.
pub fn is_key_material(s: &str) -> bool {
    let s = s.trim();
    if is_private_key(s) {
        return true;
    }
    let longest_run = s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::len)
        .max()
        .unwrap_or(0);
    !s.chars().any(char::is_whitespace)
        && s.chars().any(|c| c.is_ascii_digit())
        && s.chars().any(|c| c.is_ascii_alphabetic())
        && longest_run >= 16
}

fn is_private_key(s: &str) -> bool {
    s.contains("-----BEGIN") && s.contains("PRIVATE KEY")
}

fn decode_b64(s: &str) -> Option<String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(s.trim()).ok()?;
    String::from_utf8(bytes).ok().filter(|p| !p.is_empty())
}

/// Leave out images: strings under `icon`/`logo` fields (data URLs, SVG)
/// longer than a name or a path would be.
pub fn strip_images(value: &mut Value) {
    fn walk(value: &mut Value, image: bool) {
        match value {
            Value::Object(map) => {
                for (k, v) in map.iter_mut() {
                    let k = k.to_ascii_lowercase();
                    walk(v, image || k.contains("icon") || k.contains("logo"));
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| walk(v, image)),
            Value::String(s) if image && (s.len() > 200 || s.starts_with("data:") || s.contains("<svg")) => {
                *s = format!("[image left out, {} bytes]", s.len());
            }
            _ => {}
        }
    }
    walk(value, false)
}

/// `scheme://user:password@host` → `scheme://[redacted]@host`.
pub fn scrub_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        // The authority ends at the first of these; userinfo is before an
        // `@` in it, with a `:` (a bare `user@` is no secret).
        let end = tail
            .find(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        match authority.rfind('@') {
            Some(at) if authority[..at].contains(':') => {
                out.push_str(REDACTED);
                out.push_str(&authority[at..]);
            }
            _ => out.push_str(authority),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// A zip of a few files, deflated. Enough for a bundle (no zip64: well
/// under 4 GB).
struct ZipWriter {
    out: Vec<u8>,
    central: Vec<u8>,
    count: u16,
    time: (u16, u16),
}

impl ZipWriter {
    fn new() -> Self {
        use chrono::{Datelike, Timelike};
        let now = chrono::Local::now();
        let date =
            (((now.year().clamp(1980, 2107) - 1980) as u16) << 9) | ((now.month() as u16) << 5) | now.day() as u16;
        let time = ((now.hour() as u16) << 11) | ((now.minute() as u16) << 5) | (now.second() as u16 / 2);
        Self {
            out: Vec::new(),
            central: Vec::new(),
            count: 0,
            time: (time, date),
        }
    }

    fn add(&mut self, name: &str, data: &[u8]) {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let crc = crc.sum();
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        let _ = enc.write_all(data);
        let packed = enc.finish().unwrap_or_default();
        let offset = self.out.len() as u32;
        let name = name.as_bytes();
        let (time, date) = self.time;
        // Bit 11: the name is UTF-8.
        let flags: u16 = 1 << 11;

        let le16 = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_le_bytes());
        let le32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_le_bytes());

        let o = &mut self.out;
        le32(o, 0x0403_4b50);
        le16(o, 20);
        le16(o, flags);
        le16(o, 8);
        le16(o, time);
        le16(o, date);
        le32(o, crc);
        le32(o, packed.len() as u32);
        le32(o, data.len() as u32);
        le16(o, name.len() as u16);
        le16(o, 0);
        o.extend_from_slice(name);
        o.extend_from_slice(&packed);

        let c = &mut self.central;
        le32(c, 0x0201_4b50);
        le16(c, 20);
        le16(c, 20);
        le16(c, flags);
        le16(c, 8);
        le16(c, time);
        le16(c, date);
        le32(c, crc);
        le32(c, packed.len() as u32);
        le32(c, data.len() as u32);
        le16(c, name.len() as u16);
        le16(c, 0); // extra
        le16(c, 0); // comment
        le16(c, 0); // disk
        le16(c, 0); // internal attributes
        le32(c, 0o100644 << 16); // external: a regular file, rw-r--r--
        le32(c, offset);
        c.extend_from_slice(name);
        self.count += 1;
    }

    fn finish(mut self) -> Vec<u8> {
        let start = self.out.len() as u32;
        let size = self.central.len() as u32;
        self.out.append(&mut self.central);
        let o = &mut self.out;
        o.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        o.extend_from_slice(&[0, 0, 0, 0]);
        o.extend_from_slice(&self.count.to_le_bytes());
        o.extend_from_slice(&self.count.to_le_bytes());
        o.extend_from_slice(&size.to_le_bytes());
        o.extend_from_slice(&start.to_le_bytes());
        o.extend_from_slice(&[0, 0]);
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A config with secrets everywhere Orca keeps them.
    fn config() -> Value {
        json!({
            "schema_version": 3,
            "api_token": "0123456789abcdef0123456789abcdef",
            "anthropic_api_key": "sk-ant-api03-secretsecret",
            "openai_api_key": "sk-1",
            "webhook_secret": "whsec_hookhookhook",
            "telemetry": false,
            "registries": [
                { "server": "ghcr.io", "name": "GitHub", "username": "edvin",
                  "password_b64": "aHVudGVyMjIyMjI=" }
            ],
            "remote_hosts": [
                { "id": "h1", "name": "box", "url": "https://box:9477", "token": "remote-token-value" }
            ],
            "deploy_rules": [
                { "id": "r1", "name": "web", "image_pattern": "web:*", "webhook_secret": "rule-secret-value" }
            ],
            "gateway": {
                "domain": "orca.localhost",
                "custom_cert": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
                "custom_key": "-----BEGIN PRIVATE KEY-----\nMIIEv\n-----END PRIVATE KEY-----",
                "landing": { "logo": format!("data:image/png;base64,{}", "A".repeat(500)) }
            },
            "databases": {
                "servers": { "orca:mysql-8.4": { "version": "8.4", "root_password": "root-pw-value", "port": 3306 } },
                "users": { "workspace:mysql": { "billing": "billing-db-pw", "crm": "crm-db-pw" } }
            },
            "workspace": {
                "name": "team",
                "project_paths": { "billing": "/Users/me/projects/billing" },
                "deep": { "deeper": { "client_secret": "nested-secret-value", "tokens": ["t-one-value", "t-two-value"] } }
            },
            "projects": [ { "key": "customer-portal-frontend", "dir_key": "/Users/me/projects/billing", "license_key": "lk_9f8e7d6c5b4a39281706" } ],
            "token_count": 3
        })
    }

    #[test]
    fn no_token_or_password_value_survives() {
        let mut v = config();
        let r = redact(&mut v);
        let text = serde_json::to_string(&v).unwrap();
        for secret in [
            "0123456789abcdef0123456789abcdef",
            "sk-ant-api03-secretsecret",
            "sk-1",
            "whsec_hookhookhook",
            "aHVudGVyMjIyMjI=",
            "remote-token-value",
            "rule-secret-value",
            "MIIEv",
            "root-pw-value",
            "billing-db-pw",
            "crm-db-pw",
            "nested-secret-value",
            "t-one-value",
            "t-two-value",
        ] {
            assert!(!text.contains(secret), "{secret} survived: {text}");
        }
        // The decoded registry password is among what's scrubbed from logs.
        assert!(r.secrets.iter().any(|s| s == "hunter22222"));
    }

    #[test]
    fn nested_keys_are_covered() {
        let mut v = config();
        let r = redact(&mut v);
        for path in [
            "api_token",
            "registries[0].password_b64",
            "remote_hosts[0].token",
            "deploy_rules[0].webhook_secret",
            "gateway.custom_key",
            "databases.servers.orca:mysql-8.4.root_password",
            "databases.users.workspace:mysql.billing",
            "workspace.deep.deeper.client_secret",
            "workspace.deep.deeper.tokens[1]",
            "projects[0].license_key",
        ] {
            assert!(r.paths.iter().any(|p| p == path), "{path} not redacted: {:?}", r.paths);
        }
        assert_eq!(v["workspace"]["deep"]["deeper"]["tokens"][0], REDACTED);
        assert_eq!(v["databases"]["users"]["workspace:mysql"]["crm"], REDACTED);
    }

    #[test]
    fn what_isnt_secret_stays() {
        let mut v = config();
        redact(&mut v);
        assert_eq!(v["gateway"]["domain"], "orca.localhost");
        // A certificate is public.
        assert!(v["gateway"]["custom_cert"].as_str().unwrap().contains("MIIB"));
        assert_eq!(v["registries"][0]["username"], "edvin");
        assert_eq!(v["projects"][0]["key"], "customer-portal-frontend");
        assert_eq!(v["projects"][0]["dir_key"], "/Users/me/projects/billing");
        assert_eq!(v["token_count"], 3);
        assert_eq!(v["databases"]["servers"]["orca:mysql-8.4"]["port"], 3306);
        assert_eq!(v["telemetry"], false);
    }

    #[test]
    fn a_private_key_goes_wherever_it_is() {
        let mut v = json!({ "notes": ["-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----"] });
        redact(&mut v);
        assert_eq!(v["notes"][0], REDACTED);
    }

    #[test]
    fn images_are_left_out() {
        let mut v = config();
        strip_images(&mut v);
        let logo = v["gateway"]["landing"]["logo"].as_str().unwrap();
        assert!(logo.starts_with("[image left out"), "{logo}");
        let mut w = json!({ "projects": [{ "icon": "postgres", "icons": ["<svg viewBox='0 0 1 1'/>"] }] });
        strip_images(&mut w);
        assert_eq!(w["projects"][0]["icon"], "postgres");
        assert!(
            w["projects"][0]["icons"][0]
                .as_str()
                .unwrap()
                .starts_with("[image left out")
        );
    }

    #[test]
    fn url_credentials_are_scrubbed() {
        assert_eq!(
            scrub_url_credentials("HTTPProxy: http://me:pw@proxy:3128/x and https://ok.example/a@b"),
            "HTTPProxy: http://[redacted]@proxy:3128/x and https://ok.example/a@b"
        );
        assert_eq!(
            scrub_url_credentials("ssh://git@github.com/x"),
            "ssh://git@github.com/x"
        );
    }

    #[test]
    fn secrets_are_scrubbed_from_the_logs_too() {
        let mut b = Bundle::new();
        b.add_json("config.json", "config", &config());
        b.add_text(
            "daemon.log",
            "log",
            "auth with 0123456789abcdef0123456789abcdef ok\nlogin hunter22222\n",
        );
        let zip = b.into_zip("test");
        let files = unzip(&zip);
        let log = &files.iter().find(|(n, _)| n == "daemon.log").unwrap().1;
        assert!(!log.contains("0123456789abcdef"), "{log}");
        assert!(!log.contains("hunter22222"), "{log}");
        let readme = &files[0];
        assert_eq!(readme.0, "README.txt");
        assert!(readme.1.contains("config.json: api_token"));
        assert!(readme.1.contains("replaced, in: daemon.log"));
        let config = &files.iter().find(|(n, _)| n == "config.json").unwrap().1;
        assert!(!config.contains("billing-db-pw"));
    }

    /// Read the zip back (the local headers, in order).
    fn unzip(zip: &[u8]) -> Vec<(String, String)> {
        use std::io::Read;
        let mut out = Vec::new();
        let mut i = 0;
        let u16_at = |i: usize| u16::from_le_bytes([zip[i], zip[i + 1]]) as usize;
        let u32_at = |i: usize| u32::from_le_bytes(zip[i..i + 4].try_into().unwrap());
        while u32_at(i) == 0x0403_4b50 {
            let crc = u32_at(i + 14);
            let (packed, size) = (u32_at(i + 18) as usize, u32_at(i + 22) as usize);
            let (n, extra) = (u16_at(i + 26), u16_at(i + 28));
            let name = String::from_utf8(zip[i + 30..i + 30 + n].to_vec()).unwrap();
            let start = i + 30 + n + extra;
            let mut data = Vec::new();
            flate2::read::DeflateDecoder::new(&zip[start..start + packed])
                .read_to_end(&mut data)
                .unwrap();
            assert_eq!(data.len(), size);
            let mut c = flate2::Crc::new();
            c.update(&data);
            assert_eq!(c.sum(), crc);
            out.push((name, String::from_utf8(data).unwrap()));
            i = start + packed;
        }
        // Then the central directory and its end.
        assert_eq!(u32_at(i), 0x0201_4b50);
        let end = zip.len() - 22;
        assert_eq!(u32_at(end), 0x0605_4b50);
        assert_eq!(u16_at(end + 10), out.len());
        out
    }
}
