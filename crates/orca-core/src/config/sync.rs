//! Keeping config.json consistent between the processes that write it.
//!
//! The daemon holds the config in memory for its whole life and saves it
//! after each change; the CLI and the app write the file too (through the
//! daemon's API when it runs, directly when it doesn't). A plain save of the
//! daemon's copy would put back every value another process changed since
//! the daemon loaded the file.
//!
//! So a save is a three-way merge, done under an exclusive lock on
//! `.config.lock` next to the file, with the file read again inside it:
//!
//! - *base*: this copy as it was when loaded or last saved (serialized),
//! - *ours*: this copy now,
//! - *theirs*: the file now.
//!
//! Walking the JSON objects key by key (recursively, so `gateway.domain` and
//! `gateway.routes` are separate), a value this copy didn't change since
//! base takes the file's value, and one it did change is written. An array
//! or scalar is one value. Keys this version doesn't know (a newer Orca's)
//! are kept, as no copy here ever changes them.
//!
//! The copy in memory isn't updated with the other process's values (a save
//! takes `&self`), but they're never reverted: base stays at our own value,
//! so the next save again finds the key unchanged by us and keeps the
//! file's. The edge: setting a key back to the exact value this copy last
//! had is indistinguishable from not touching it, and the file's value wins.
//! Changes made through the daemon's API don't have this problem: the
//! daemon changes its own copy.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::OrcaConfig;

/// The config file's format version this build writes.
///
/// To change the format: bump this and add a step to [`migrate`]. A file
/// with an older version is copied to `config.json.bak-<version>` before it
/// is first overwritten.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

/// Files written before `schema_version` existed.
pub(super) fn legacy_schema_version() -> u32 {
    0
}

/// Maximum permitted config file size. A hostile or corrupted config
/// several gigabytes in size would otherwise OOM the daemon on startup.
/// Real configs are a few KB.
const MAX_CONFIG_BYTES: u64 = 8 * 1024 * 1024;

/// What a config copy was loaded or last saved as.
#[derive(Clone)]
struct Snapshot {
    /// The copy, serialized, before any migration.
    base: Value,
    /// The file's bytes then, to tell whether someone else wrote it since.
    file_hash: Option<[u8; 32]>,
    file_mtime: Option<std::time::SystemTime>,
}

/// A config copy's [`Snapshot`]. Interior mutability, as `save` takes
/// `&self`; cloned with the config, so a clone saved on its own merges
/// against what it was cloned from.
#[derive(Default)]
pub(super) struct DiskState(std::sync::Mutex<Option<Snapshot>>);

impl DiskState {
    fn get(&self) -> Option<Snapshot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, snapshot: Snapshot) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(snapshot);
    }
}

impl Clone for DiskState {
    fn clone(&self) -> Self {
        Self(std::sync::Mutex::new(self.get()))
    }
}

impl std::fmt::Debug for DiskState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DiskState")
    }
}

/// The exclusive lock every config.json writer takes: an advisory lock
/// (flock / LockFileEx) on `.config.lock` next to the file. Released on drop.
/// Never take it twice in one thread: flock tracks the open file, so a
/// second open of the lock file blocks on the first.
pub struct ConfigLock {
    _file: std::fs::File,
}

impl ConfigLock {
    pub fn acquire(config: &Path) -> anyhow::Result<Self> {
        let parent = parent_of(config)?;
        std::fs::create_dir_all(parent)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(parent.join(".config.lock"))?;
        use fs2::FileExt;
        file.lock_exclusive()
            .map_err(|e| anyhow::anyhow!("failed to acquire config lock: {e}"))?;
        Ok(Self { _file: file })
    }
}

fn parent_of(path: &Path) -> anyhow::Result<&Path> {
    path.parent()
        .ok_or_else(|| anyhow::anyhow!("invalid config path {}: no parent", path.display()))
}

/// The file's bytes, or None if there is none.
fn read_file(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    let md = match std::fs::metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if md.len() > MAX_CONFIG_BYTES {
        anyhow::bail!(
            "config file {} is suspiciously large ({} bytes); refusing to load",
            path.display(),
            md.len()
        );
    }
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn hash(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn mtime(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The file's format version: missing is a file from before versions.
fn version_of(file: &Value) -> u32 {
    file.get("schema_version")
        .and_then(Value::as_u64)
        .map_or(legacy_schema_version(), |v| v.try_into().unwrap_or(u32::MAX))
}

/// Bring a config read from an older file up to [`CURRENT_SCHEMA_VERSION`].
/// Each format change adds a step here; version 1 only added the field.
fn migrate(cfg: &mut OrcaConfig) {
    if cfg.schema_version >= CURRENT_SCHEMA_VERSION {
        return;
    }
    // 0 -> 1: nothing to convert.
    cfg.schema_version = CURRENT_SCHEMA_VERSION;
}

pub(super) fn load(path: &Path) -> anyhow::Result<OrcaConfig> {
    let Some(bytes) = read_file(path)? else {
        let cfg = OrcaConfig::default();
        // Base is the defaults: keys this copy never sets take whatever
        // another process writes before it's saved.
        cfg.disk.set(Snapshot {
            base: serde_json::to_value(&cfg)?,
            file_hash: None,
            file_mtime: None,
        });
        return Ok(cfg);
    };
    let text = String::from_utf8(bytes.clone())
        .map_err(|e| anyhow::anyhow!("config at {} is not valid UTF-8: {e}", path.display()))?;
    let mut cfg: OrcaConfig = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("config at {} is not valid JSON: {e}", path.display()))?;
    // Before migrating, so what a migration changes counts as ours to write.
    let base = serde_json::to_value(&cfg)?;
    migrate(&mut cfg);
    cfg.disk.set(Snapshot {
        base,
        file_hash: Some(hash(&bytes)),
        file_mtime: mtime(path),
    });
    Ok(cfg)
}

/// Save `cfg` to `path`; the caller holds `path`'s [`ConfigLock`].
pub(super) fn save_locked(cfg: &OrcaConfig, path: &Path, _lock: &ConfigLock) -> anyhow::Result<()> {
    let ours = serde_json::to_value(cfg)?;
    let snapshot = cfg.disk.get();
    let file = read_file(path)?;

    let theirs = match &file {
        None => None,
        Some(bytes) => match serde_json::from_slice::<Value>(bytes) {
            Ok(v @ Value::Object(_)) => Some(v),
            _ => {
                tracing::warn!("{} is not a JSON object; replacing it", path.display());
                backup(path, "unreadable")?;
                None
            }
        },
    };

    if let Some(theirs) = &theirs {
        let version = version_of(theirs);
        if version < CURRENT_SCHEMA_VERSION {
            backup(path, &version.to_string())?;
        }
    }

    let contents = match (&theirs, &snapshot) {
        (Some(theirs), Some(snap)) => {
            let changed_elsewhere =
                snap.file_hash.as_ref() != file.as_deref().map(hash).as_ref() || snap.file_mtime != mtime(path);
            if changed_elsewhere {
                tracing::info!(
                    "{} changed outside this process since it was loaded; keeping those changes",
                    path.display()
                );
            }
            merge(Some(&ours), Some(&snap.base), Some(theirs)).unwrap_or_else(|| ours.clone())
        }
        // No file: nothing to merge. No snapshot (a config built in code,
        // not loaded): this copy is the whole truth, as before.
        _ => ours.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&contents)?;
    write_atomic(path, &bytes)?;
    cfg.disk.set(Snapshot {
        base: ours,
        file_hash: Some(hash(&bytes)),
        file_mtime: mtime(path),
    });
    Ok(())
}

/// Copy the file to `<name>.bak-<suffix>`, once: the first copy is the one
/// from before Orca changed it.
fn backup(path: &Path, suffix: &str) -> anyhow::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("config.json");
    let dest: PathBuf = parent_of(path)?.join(format!("{name}.bak-{suffix}"));
    if dest.exists() {
        return Ok(());
    }
    let bytes = std::fs::read(path)?;
    write_atomic(&dest, &bytes)?;
    tracing::info!("Kept a copy of {} as {}", path.display(), dest.display());
    Ok(())
}

/// The three-way merge (see the module docs). None: the key is absent.
pub(super) fn merge(ours: Option<&Value>, base: Option<&Value>, theirs: Option<&Value>) -> Option<Value> {
    if ours == base {
        return theirs.cloned();
    }
    match (ours, theirs) {
        (Some(Value::Object(o)), Some(Value::Object(t))) => {
            let b = base.and_then(Value::as_object);
            let mut out = Map::new();
            for key in o.keys().chain(t.keys().filter(|k| !o.contains_key(*k))) {
                if let Some(v) = merge(o.get(key), b.and_then(|b| b.get(key)), t.get(key)) {
                    out.insert(key.clone(), v);
                }
            }
            Some(Value::Object(out))
        }
        _ => ours.cloned(),
    }
}

/// Write `bytes` to `path` atomically: a new temp file in the same directory
/// (create_new, so never through a symlink), mode 0600 on Unix, fsync,
/// rename over the destination, fsync the directory.
pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = parent_of(path)?;
    std::fs::create_dir_all(parent)?;
    let mut rng_bytes = [0u8; 8];
    getrandom::getrandom(&mut rng_bytes).map_err(|e| anyhow::anyhow!("failed to read OS RNG for temp suffix: {e}"))?;
    let suffix: String = rng_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let tmp_path = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("config.json"),
        suffix
    ));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write = || -> std::io::Result<()> {
        let mut f = opts.open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()
    };
    if let Err(e) = write() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600)) {
            tracing::warn!("failed to set 0600 on {}: {}", tmp_path.display(), e);
        }
    }

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    // Fsync the directory on Unix so the rename is durable after a crash.
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A temp directory removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let mut r = [0u8; 6];
            getrandom::getrandom(&mut r).unwrap();
            let suffix: String = r.iter().map(|b| format!("{b:02x}")).collect();
            let dir = std::env::temp_dir().join(format!("orca-config-{name}-{}-{suffix}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn config(&self) -> PathBuf {
            self.0.join("config.json")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn merge_takes_theirs_where_we_changed_nothing() {
        let base = json!({"a": 1, "g": {"domain": "localhost", "routes": []}, "list": [1]});
        let ours = json!({"a": 1, "g": {"domain": "localhost", "routes": [{"h": "x"}]}, "list": [1]});
        let theirs = json!({"a": 2, "g": {"domain": "dev.test", "routes": []}, "list": [1, 2], "new": true});
        let merged = merge(Some(&ours), Some(&base), Some(&theirs)).unwrap();
        assert_eq!(
            merged,
            json!({"a": 2, "g": {"domain": "dev.test", "routes": [{"h": "x"}]}, "list": [1, 2], "new": true})
        );
    }

    #[test]
    fn merge_writes_ours_on_conflict_and_removals() {
        let base = json!({"a": 1, "gone": 1});
        let ours = json!({"a": 3});
        let theirs = json!({"a": 2, "gone": 1});
        assert_eq!(merge(Some(&ours), Some(&base), Some(&theirs)).unwrap(), json!({"a": 3}));
    }

    /// The bug: the daemon's copy, saved after another process changed the
    /// file, put back the old values. Both changes must survive, also on
    /// the daemon's later saves.
    #[test]
    fn external_write_and_daemon_save_keep_both_changes() {
        let dir = TempDir::new("both");
        let path = dir.config();
        OrcaConfig::default().save_to(&path).unwrap();

        let mut daemon = OrcaConfig::load_from(&path).unwrap();

        // The CLI (`orca config set`) and the app's remote hosts, meanwhile.
        OrcaConfig::update_at(&path, |c| {
            c.gateway.domain = "dev.test".into();
            c.remote_hosts.push(crate::config::RemoteHost {
                id: "h1".into(),
                name: "Prod".into(),
                url: "https://prod:9477".into(),
                token: "secret".into(),
                tls_verify: true,
                tags: vec![],
            });
            Ok(())
        })
        .unwrap();

        // The daemon changes something else in the same object, and saves.
        daemon.gateway.routes.push(crate::config::GatewayRoute {
            hostname: "app.localhost".into(),
            container_name: "app".into(),
            port: 80,
            enabled: true,
            path: None,
            owner: None,
            sleeping: false,
            websocket: false,
            presentation: Default::default(),
        });
        daemon.save_to(&path).unwrap();

        let on_disk = OrcaConfig::load_from(&path).unwrap();
        assert_eq!(on_disk.gateway.domain, "dev.test");
        assert_eq!(on_disk.remote_hosts.len(), 1);
        assert_eq!(on_disk.gateway.routes.len(), 1);

        // Its next save, with its stale domain, still keeps the external one.
        daemon.stack_profiles.insert("shop".into(), vec!["dev".into()]);
        daemon.save_to(&path).unwrap();
        let on_disk = OrcaConfig::load_from(&path).unwrap();
        assert_eq!(on_disk.gateway.domain, "dev.test");
        assert_eq!(on_disk.remote_hosts.len(), 1);
        assert_eq!(on_disk.stack_profiles.len(), 1);

        // And what the daemon changes itself wins.
        daemon.gateway.domain = "daemon.test".into();
        daemon.save_to(&path).unwrap();
        assert_eq!(OrcaConfig::load_from(&path).unwrap().gateway.domain, "daemon.test");
    }

    #[test]
    fn keys_a_newer_orca_wrote_are_kept() {
        let dir = TempDir::new("unknown");
        let path = dir.config();
        std::fs::write(
            &path,
            r#"{"schema_version": 1, "api_token": "t", "from_the_future": {"x": 1}}"#,
        )
        .unwrap();
        let mut cfg = OrcaConfig::load_from(&path).unwrap();
        cfg.telemetry = true;
        cfg.save_to(&path).unwrap();
        let file = read_json(&path);
        assert_eq!(file["from_the_future"], json!({"x": 1}));
        assert_eq!(file["telemetry"], json!(true));
        assert_eq!(file["api_token"], json!("t"));
    }

    /// Writers in many threads (each its own lock file handle, as separate
    /// processes would have) each add their own key: none is lost.
    #[test]
    fn concurrent_updates_under_the_lock_lose_nothing() {
        let dir = TempDir::new("lock");
        let path = dir.config();
        OrcaConfig::default().save_to(&path).unwrap();
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..15 {
                        OrcaConfig::update_at(&path, |c| {
                            c.stack_profiles.insert(format!("t{t}-{i}"), vec![]);
                            Ok(())
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(OrcaConfig::load_from(&path).unwrap().stack_profiles.len(), 60);
    }

    #[test]
    fn a_writer_waits_for_the_lock() {
        let dir = TempDir::new("wait");
        let path = dir.config();
        OrcaConfig::default().save_to(&path).unwrap();

        let held = ConfigLock::acquire(&path).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let p = path.clone();
        let writer = std::thread::spawn(move || {
            OrcaConfig::update_at(&p, |c| {
                c.telemetry = true;
                Ok(())
            })
            .unwrap();
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(),
            "wrote while another held the lock"
        );
        assert!(!OrcaConfig::load_from(&path).unwrap().telemetry);
        drop(held);
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        writer.join().unwrap();
        assert!(OrcaConfig::load_from(&path).unwrap().telemetry);
    }

    #[test]
    fn migrating_an_older_file_backs_it_up_first() {
        let dir = TempDir::new("migrate");
        let path = dir.config();
        let original = r#"{"api_token": "abc", "telemetry": true}"#;
        std::fs::write(&path, original).unwrap();

        let cfg = OrcaConfig::load_from(&path).unwrap();
        assert_eq!(cfg.schema_version, CURRENT_SCHEMA_VERSION);
        // Loading alone writes nothing.
        assert!(!dir.0.join("config.json.bak-0").exists());

        cfg.save_to(&path).unwrap();
        let backup = dir.0.join("config.json.bak-0");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        let file = read_json(&path);
        assert_eq!(file["schema_version"], json!(CURRENT_SCHEMA_VERSION));
        assert_eq!(file["api_token"], json!("abc"));

        // A current file isn't backed up again, and the backup stays.
        cfg.save_to(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        let backups = std::fs::read_dir(&dir.0)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".bak-"))
            .count();
        assert_eq!(backups, 1);
    }

    #[test]
    fn a_newer_files_version_is_not_lowered() {
        let dir = TempDir::new("newer");
        let path = dir.config();
        std::fs::write(&path, r#"{"schema_version": 99}"#).unwrap();
        let mut cfg = OrcaConfig::load_from(&path).unwrap();
        cfg.telemetry = true;
        cfg.save_to(&path).unwrap();
        assert_eq!(read_json(&path)["schema_version"], json!(99));
        assert!(!dir.0.join("config.json.bak-99").exists());
    }

    #[test]
    fn saves_leave_no_temp_files_and_are_private() {
        let dir = TempDir::new("atomic");
        let path = dir.config();
        OrcaConfig::default().save_to(&path).unwrap();
        OrcaConfig::default().save_to(&path).unwrap();
        let names: Vec<String> = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.contains(".tmp.")), "{names:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
