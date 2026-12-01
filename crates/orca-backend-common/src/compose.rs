use std::process::Stdio;

use orca_core::compose::{ComposeOutput, ComposeRunner};
use orca_core::runtime::RuntimeKind;
use tokio::process::Command;

use crate::BollardRuntime;

impl ComposeRunner for BollardRuntime {
    async fn compose_up(&self, working_dir: &str, config_file: Option<&str>) -> anyhow::Result<ComposeOutput> {
        run_compose(self, working_dir, config_file, &["up", "-d"]).await
    }

    async fn compose_down(&self, working_dir: &str, config_file: Option<&str>) -> anyhow::Result<ComposeOutput> {
        run_compose(self, working_dir, config_file, &["down"]).await
    }

    async fn compose_restart(&self, working_dir: &str, config_file: Option<&str>) -> anyhow::Result<ComposeOutput> {
        run_compose(self, working_dir, config_file, &["restart"]).await
    }

    async fn compose_pull(&self, working_dir: &str, config_file: Option<&str>) -> anyhow::Result<ComposeOutput> {
        run_compose(self, working_dir, config_file, &["pull"]).await
    }
}

impl BollardRuntime {
    /// Run `compose <args…>` in a project directory, e.g. with `--profile`
    /// flags ahead of the subcommand.
    pub async fn compose_args(
        &self,
        working_dir: &str,
        config_file: Option<&str>,
        args: &[String],
    ) -> anyhow::Result<ComposeOutput> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run_compose(self, working_dir, config_file, &args).await
    }

    /// Run `sh -c <command>` in a running service of a compose project
    /// (`compose exec -T`), e.g. a stack's setup hook.
    pub async fn compose_exec(
        &self,
        working_dir: &str,
        config_file: Option<&str>,
        service: &str,
        command: &str,
    ) -> anyhow::Result<ComposeOutput> {
        run_compose(
            self,
            working_dir,
            config_file,
            &["exec", "-T", service, "sh", "-c", command],
        )
        .await
    }
}

async fn run_compose(
    backend: &BollardRuntime,
    working_dir: &str,
    config_file: Option<&str>,
    args: &[&str],
) -> anyhow::Result<ComposeOutput> {
    let runtime = backend.detect_runtime().await;

    let (program, base_args): (&str, Vec<&str>) = match runtime {
        RuntimeKind::Podman => ("podman", vec!["compose"]),
        RuntimeKind::Docker => ("docker", vec!["compose"]),
    };

    let mut cmd = Command::new(program);
    cmd.current_dir(working_dir);

    for arg in &base_args {
        cmd.arg(arg);
    }

    // Compose records a project started from several files as a
    // comma-separated list; each needs its own -f.
    if let Some(files) = config_file {
        for file in files.split(',').map(str::trim).filter(|f| !f.is_empty()) {
            cmd.arg("-f").arg(file);
        }
    }

    for arg in args {
        cmd.arg(arg);
    }
    let mut cmd = crate::wsl::for_engine(cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    tracing::info!("Running: {program} {} {}", base_args.join(" "), args.join(" "));

    let output = cmd.output().await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow::anyhow!("Couldn't run `{program} compose`: the {program} command wasn't found")
        } else {
            anyhow::anyhow!("Couldn't run `{program} compose`: {e}")
        }
    })?;

    let stdout = rewrite_docker_desktop_urls(&String::from_utf8_lossy(&output.stdout));
    let stderr = rewrite_docker_desktop_urls(&String::from_utf8_lossy(&output.stderr));
    #[cfg(windows)]
    let stderr = if output.status.success() {
        stderr
    } else {
        crate::wsl::explain_bind_errors(stderr).await
    };
    let exit_code = output.status.code().unwrap_or(-1);

    if !output.status.success() {
        tracing::warn!(
            "Compose command exited with {exit_code}: {}",
            stderr.lines().next().unwrap_or("(no output)")
        );
    }

    Ok(ComposeOutput {
        success: output.status.success(),
        stdout,
        stderr,
        exit_code,
    })
}

/// Rewrite `docker-desktop://` URLs to `orca://` URLs in output text.
fn rewrite_docker_desktop_urls(text: &str) -> String {
    text.replace("docker-desktop://dashboard/build/", "orca://build/")
        .replace("docker-desktop://", "orca://")
}
