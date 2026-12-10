//! Changes to Orca's Lima VM that go through `limactl`, written against a
//! runner the tests can fake: they never touch a real VM.

use std::time::Duration;

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

/// What `limactl` printed, and whether it succeeded.
pub struct Run {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `limactl` with some arguments.
pub(crate) trait LimaCtl {
    async fn run(&self, args: &[&str]) -> Result<Run, String>;
}

/// The real `limactl`, each call capped at `timeout`.
pub struct RealLimaCtl {
    pub timeout: Duration,
}

impl LimaCtl for RealLimaCtl {
    async fn run(&self, args: &[&str]) -> Result<Run, String> {
        let path = format!(
            "/opt/homebrew/bin:/usr/local/bin:{}",
            std::env::var("PATH").unwrap_or_default()
        );
        let out = tokio::time::timeout(
            self.timeout,
            tokio::process::Command::new("limactl")
                .args(args)
                .env("PATH", path)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| format!("limactl {} timed out", args.first().unwrap_or(&"")))?
        .map_err(|e| format!("couldn't run limactl: {e}"))?;
        Ok(Run {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// A VM's CPUs, memory and disk, as `limactl list --json` reports them (bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resources {
    pub cpus: u64,
    pub memory: u64,
    pub disk: u64,
}

/// The resources of VM `name` in `limactl list --json`'s output (one JSON
/// object per line).
pub fn resources_in(list_json: &str, name: &str) -> Option<Resources> {
    list_json
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["name"].as_str() == Some(name))
        .and_then(|v| {
            Some(Resources {
                cpus: v["cpus"].as_u64()?,
                memory: v["memory"].as_u64()?,
                disk: v["disk"].as_u64()?,
            })
        })
}

/// A size the way lima.yaml writes it.
fn size(bytes: u64) -> String {
    if bytes.is_multiple_of(GIB) {
        format!("{}GiB", bytes / GIB)
    } else if bytes.is_multiple_of(MIB) {
        format!("{}MiB", bytes / MIB)
    } else {
        format!("{bytes}B")
    }
}

fn last_line(text: &str) -> String {
    text.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("no output")
        .trim()
        .to_string()
}

/// Stop VM `name`, set its resources and start it again. When the edit or
/// the start fails, the previous CPUs and memory (and disk, unless the edit
/// grew it: a disk doesn't shrink) are put back and the VM is started again,
/// so a failed change never leaves it stopped. The error says what failed
/// and what state the VM is in now.
pub async fn change_resources(ctl: &impl LimaCtl, name: &str, cpus: u32, memory_gib: u32, disk_gib: u32) -> Result<(), String> {
    let wanted = Resources {
        cpus: cpus.into(),
        memory: u64::from(memory_gib) * GIB,
        disk: u64::from(disk_gib) * GIB,
    };
    let before = match ctl.run(&["list", "--json"]).await {
        Ok(r) if r.ok => resources_in(&r.stdout, name),
        _ => None,
    };

    let _ = ctl.run(&["stop", name]).await;

    let set = format!(
        ".cpus = {} | .memory = \"{}\" | .disk = \"{}\"",
        wanted.cpus,
        size(wanted.memory),
        size(wanted.disk)
    );
    let failure = match ctl.run(&["edit", name, "--set", &set]).await {
        Ok(r) if r.ok => match ctl.run(&["start", name]).await {
            Ok(r) if r.ok => return Ok(()),
            Ok(r) => format!("the VM didn't start with the new settings: {}", last_line(&r.stderr)),
            Err(e) => format!("the VM didn't start with the new settings: {e}"),
        },
        // The edit didn't apply: lima.yaml still holds the previous settings.
        Ok(r) => return Err(start_again(ctl, name, format!("limactl edit failed: {}", last_line(&r.stderr))).await),
        Err(e) => return Err(start_again(ctl, name, format!("limactl edit failed: {e}")).await),
    };

    let Some(before) = before else {
        return Err(format!(
            "{failure}. Orca couldn't read the previous settings to put them back; set them on the Settings page."
        ));
    };
    let mut set = format!(".cpus = {} | .memory = \"{}\"", before.cpus, size(before.memory));
    if before.disk >= wanted.disk {
        set.push_str(&format!(" | .disk = \"{}\"", size(before.disk)));
    }
    let _ = ctl.run(&["stop", name]).await;
    match ctl.run(&["edit", name, "--set", &set]).await {
        Ok(r) if r.ok => {}
        Ok(r) => {
            return Err(format!(
                "{failure}. Putting the previous settings back failed too ({}); the VM is stopped.",
                last_line(&r.stderr)
            ));
        }
        Err(e) => return Err(format!("{failure}. Putting the previous settings back failed too ({e}); the VM is stopped.")),
    }
    let back = format!("{} CPUs, {} memory", before.cpus, size(before.memory));
    Err(start_again(ctl, name, format!("{failure}. Orca put the previous settings back ({back})")).await)
}

/// Start the VM after a failed change, and say how that went.
async fn start_again(ctl: &impl LimaCtl, name: &str, failure: String) -> String {
    match ctl.run(&["start", name]).await {
        Ok(r) if r.ok => format!("{failure}, and started the VM again."),
        Ok(r) => format!("{failure}, but the VM didn't start again: {}", last_line(&r.stderr)),
        Err(e) => format!("{failure}, but the VM didn't start again: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Answers each `limactl` subcommand from a script, and records the calls.
    struct Fake {
        calls: Mutex<Vec<String>>,
        /// `(prefix of the joined args, ok, output)`, first match wins; used once.
        script: Mutex<Vec<(&'static str, bool, &'static str)>>,
    }

    impl Fake {
        fn new(script: Vec<(&'static str, bool, &'static str)>) -> Self {
            Fake {
                calls: Mutex::new(Vec::new()),
                script: Mutex::new(script),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl LimaCtl for Fake {
        async fn run(&self, args: &[&str]) -> Result<Run, String> {
            let joined = args.join(" ");
            self.calls.lock().unwrap().push(joined.clone());
            let mut script = self.script.lock().unwrap();
            let (ok, out) = match script.iter().position(|(p, _, _)| joined.starts_with(p)) {
                Some(i) => {
                    let (_, ok, out) = script.remove(i);
                    (ok, out)
                }
                None => (true, ""),
            };
            Ok(Run {
                ok,
                stdout: out.to_string(),
                stderr: if ok { String::new() } else { out.to_string() },
            })
        }
    }

    const LIST: &str = r#"{"name":"orca","status":"Running","cpus":4,"memory":8589934592,"disk":107374182400}"#;

    #[test]
    fn reads_and_writes_sizes() {
        assert_eq!(
            resources_in(&format!("{{\"name\":\"other\"}}\n{LIST}\n"), "orca"),
            Some(Resources {
                cpus: 4,
                memory: 8 * GIB,
                disk: 100 * GIB
            })
        );
        assert_eq!(size(8 * GIB), "8GiB");
        assert_eq!(size(1536 * MIB), "1536MiB");
        assert_eq!(size(1000), "1000B");
    }

    #[tokio::test]
    async fn a_change_that_works() {
        let fake = Fake::new(vec![("list", true, LIST)]);
        change_resources(&fake, "orca", 6, 12, 120).await.unwrap();
        assert_eq!(
            fake.calls(),
            [
                "list --json",
                "stop orca",
                "edit orca --set .cpus = 6 | .memory = \"12GiB\" | .disk = \"120GiB\"",
                "start orca"
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_edit_starts_the_vm_again() {
        let fake = Fake::new(vec![("list", true, LIST), ("edit", false, "yaml: bad")]);
        let err = change_resources(&fake, "orca", 6, 12, 120).await.unwrap_err();
        assert!(err.contains("yaml: bad") && err.contains("started the VM again"), "{err}");
        assert_eq!(fake.calls().last().unwrap(), "start orca");
    }

    #[tokio::test]
    async fn a_failed_start_puts_the_previous_settings_back() {
        let fake = Fake::new(vec![("list", true, LIST), ("start", false, "not enough memory")]);
        let err = change_resources(&fake, "orca", 6, 12, 120).await.unwrap_err();
        assert!(err.contains("not enough memory") && err.contains("started the VM again"), "{err}");
        let calls = fake.calls();
        // The disk grew, so it's left as it is.
        assert_eq!(calls[calls.len() - 2], "edit orca --set .cpus = 4 | .memory = \"8GiB\"");
        assert_eq!(calls.last().unwrap(), "start orca");
    }

    #[tokio::test]
    async fn a_smaller_disk_is_put_back_too() {
        let fake = Fake::new(vec![("list", true, LIST), ("start", false, "boom")]);
        let _ = change_resources(&fake, "orca", 2, 4, 50).await;
        assert!(
            fake.calls()
                .contains(&"edit orca --set .cpus = 4 | .memory = \"8GiB\" | .disk = \"100GiB\"".to_string())
        );
    }

    #[tokio::test]
    async fn says_when_the_vm_stays_stopped() {
        let fake = Fake::new(vec![
            ("list", true, LIST),
            ("start", false, "boom"),
            ("start", false, "still broken"),
        ]);
        let err = change_resources(&fake, "orca", 6, 12, 120).await.unwrap_err();
        assert!(err.contains("didn't start again: still broken"), "{err}");
    }
}
