//! A joined workspace (see `orca_core::workspace`): cloning it, applying its
//! network, gateway domain and certificate, shared services and routes, and
//! setting up its projects (clone, `.env` with secrets, setup command,
//! start). Long steps run as jobs the app and AI tools can follow.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::extract::{Path as UrlPath, Query, State};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use orca_core::config::{
    GatewayRoute, GatewayTlsMode, PreviousGateway, RoutePresentation, WorkspaceRef, WorkspaceUpdate,
};
use orca_core::runtime::{ContainerRuntime, ContainerState};
use orca_core::workspace::{self as schema, SecretRef, WorkspaceFile, WorkspaceRoute};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::api::ApiError;
use crate::dev::jobs::JobHandle;
use crate::state::AppState;

/// Owner of the workspace's own routes; a project's are `workspace:<name>:<project>`.
const OWNER: &str = "workspace:";

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/workspace", get(status))
        .route("/workspace/join", post(join))
        .route("/workspace/suggest-folder", get(suggest_folder_route))
        .route("/workspace/check", post(check_machine))
        .route("/workspace/update", post(update).get(pending_update))
        .route("/workspace/update/apply", post(apply_update))
        .route("/workspace/update/dismiss", post(dismiss_update))
        .route("/workspace/leave", post(leave))
        .route("/workspace/import-haproxy", post(import_haproxy))
        .route("/workspace/projects/{key}/setup", post(setup))
        .route("/workspace/projects/{key}/env", put(set_env))
        .route("/workspace/projects/{key}/secrets", post(fetch_secrets))
        .route("/workspace/projects/{key}/folder", put(set_folder))
        .route("/workspace/clone-into", put(set_clone_into))
}

/// 202 with the job, for the caller to follow.
async fn accepted(job: JobHandle) -> axum::response::Response {
    (axum::http::StatusCode::ACCEPTED, Json(job.snapshot().await)).into_response()
}

/// The joined workspace, its parsed file and its folder.
async fn current(state: &AppState) -> Result<(WorkspaceRef, WorkspaceFile, PathBuf), ApiError> {
    let ws = state
        .config
        .lock()
        .await
        .workspace
        .clone()
        .ok_or_else(|| ApiError::bad_request("No workspace joined yet"))?;
    let dir = PathBuf::from(&ws.path);
    let file = WorkspaceFile::load(&dir).map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok((ws, file, dir))
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// A path for people to read: `~/code/acme` rather than the full home path.
fn tilde(path: &Path) -> String {
    match path.strip_prefix(home()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// `git`, never prompting: credentials come from the developer's SSH agent
/// or credential helper, and a first-time host key is accepted as `ssh`
/// does when you type "yes".
pub(crate) fn git() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("PATH", crate::dev::ops::cli_path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "protocol.ext.allow=never"])
        .stdin(Stdio::null());
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=15",
        );
    }
    cmd
}

/// Run a command, every output line into the job's log.
pub(crate) async fn run_logged(job: &JobHandle, cmd: Command, shown: &str) -> Result<()> {
    let (code, tail) = run_command(Some(job), cmd, shown).await?;
    if code != 0 {
        anyhow::bail!("{}", failed_message(shown, &tail));
    }
    Ok(())
}

fn failed_message(shown: &str, tail: &str) -> String {
    if tail.is_empty() {
        format!("`{shown}` failed")
    } else {
        format!("`{shown}` failed:\n{tail}")
    }
}

/// Run a command, every output line into the job's log when there is one,
/// else the daemon's. Returns its exit code (never 0 when it failed) and the
/// last lines of its output.
async fn run_command(job: Option<&JobHandle>, mut cmd: Command, shown: &str) -> Result<(i32, String)> {
    match job {
        Some(job) => job.log(format!("$ {shown}")).await,
        None => tracing::info!("$ {shown}"),
    }
    if let Some(job) = job {
        if job.is_cancelled().await {
            anyhow::bail!("cancelled");
        }
        JobHandle::prepare(&mut cmd);
    }
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("could not run `{shown}`"))?;
    let _running = match job {
        Some(job) => job.track(child.id()).await?,
        None => None,
    };
    let (out, err) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    // The last lines of both streams: tools such as yarn print their errors
    // to stdout.
    let tail = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let follow = |stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>| {
        let (job, tail) = (job.cloned(), tail.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                {
                    let mut t = tail.lock().unwrap();
                    t.push_back(l.clone());
                    if t.len() > 8 {
                        t.pop_front();
                    }
                }
                match &job {
                    Some(job) => job.log(l).await,
                    None => tracing::info!("{l}"),
                }
            }
        })
    };
    let (t1, t2) = (follow(Box::new(out)), follow(Box::new(err)));
    let status = child.wait().await?;
    let _ = tokio::join!(t1, t2);
    let tail = tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n");
    let code = match status.code() {
        _ if status.success() => 0,
        Some(c) if c != 0 => c,
        _ => -1,
    };
    Ok((code, tail))
}

/// A shell command from the workspace file (`setup: just setup`) or an
/// orca.yaml (`seed:`), in `dir`: `sh -c`, or `cmd /C` on Windows.
pub(crate) fn shell(command: &str, dir: &Path) -> Command {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };
    // The user's own PATH first, as in their terminal, so a setup command
    // finds the node or pnpm they'd get there (nvm's, say).
    let path = match crate::dev::ops::user_shell_path() {
        Some(user) => format!("{user}:{}", crate::dev::ops::cli_path()),
        None => crate::dev::ops::cli_path(),
    };
    cmd.current_dir(dir).env("PATH", path).stdin(Stdio::null());
    cmd
}

/// The folder a repo URL clones into by default: `~/code/<name>`.
fn default_clone_dir(repo: &str) -> PathBuf {
    suggest_folder(&home(), &clone_candidates(repo)[0]).dir
}

/// What to clone for what someone typed. A clone address or a folder is
/// used as given. A repo's web page (`https://git.example.com/team/ws`, from
/// the browser, even a branch or file in it) or a bare
/// `git.example.com/team/ws` gives its SSH address, then its HTTPS one, to
/// be tried in that order.
fn clone_candidates(input: &str) -> Vec<String> {
    let input = input.trim();
    let as_given = || vec![input.to_string()];
    let (rest, web) = match input.split_once("://") {
        Some((scheme, _)) if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") => {
            return as_given();
        }
        Some(_) if input.ends_with(".git") => return as_given(),
        Some((_, rest)) => (rest, true),
        None => (input, false),
    };
    // `git@host:team/ws.git`, a folder, or `team/ws` (no host).
    if !web && (rest.contains(['@', ':']) || rest.starts_with(['/', '.', '~'])) {
        return as_given();
    }
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let Some((host, path)) = rest.split_once('/') else {
        return as_given();
    };
    let host = host.rsplit('@').next().unwrap_or(host);
    if !host.contains('.') {
        return as_given();
    }
    // The repo, not a page in it: GitLab's `/-/…`, GitHub's and Gitea's
    // `/tree/…`, `/blob/…`, `/src/…`.
    let mut segments: Vec<&str> = Vec::new();
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        if seg == "-" || (segments.len() >= 2 && matches!(seg, "tree" | "blob" | "src" | "commits")) {
            break;
        }
        segments.push(seg);
    }
    if segments.len() < 2 {
        return as_given();
    }
    let path = segments.join("/");
    let path = path.trim_end_matches(".git");
    let mut out = Vec::new();
    // SSH can't take a web port (`host:8443`).
    if !host.contains(':') {
        out.push(format!("git@{host}:{path}.git"));
    }
    out.push(format!("https://{host}/{path}.git"));
    out
}

/// The first of `candidates` git can reach, each tried with `git ls-remote`.
async fn reachable_repo(job: &JobHandle, candidates: &[String]) -> Result<String> {
    for url in candidates {
        let mut cmd = git();
        cmd.args(["ls-remote", "--", url, "HEAD"]);
        if run_logged(job, cmd, &format!("git ls-remote {url} HEAD")).await.is_ok() {
            return Ok(url.clone());
        }
    }
    anyhow::bail!(
        "Couldn't reach the repository as {}. Check the address, and that you have access with your SSH key or a saved login.",
        candidates.join(" or ")
    )
}

/// Folders people commonly keep their checkouts in, under their home, in
/// order of preference (matched ignoring case).
const CODE_FOLDERS: &[&str] = &[
    "code",
    "projects",
    "src",
    "dev",
    "developer",
    "development",
    "work",
    "git",
    "repos",
    "workspace",
    "sites",
];

/// Where to clone a workspace, which decides where its projects go (beside
/// it): a copy of it already in a code folder, else the code folder with
/// the most checkouts, else `~/code`.
#[derive(Debug, PartialEq)]
struct FolderSuggestion {
    dir: PathBuf,
    /// The workspace is already there: it's joined where it is.
    existing: bool,
    /// Git checkouts beside it.
    checkouts: usize,
}

fn suggest_folder(home: &Path, repo: &str) -> FolderSuggestion {
    let name = repo
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or("workspace")
        .trim_end_matches(".git");
    let name = if name.is_empty() || name == "." || name == ".." {
        "workspace"
    } else {
        name
    };
    let checkouts = |dir: &Path| {
        std::fs::read_dir(dir)
            .map(|d| d.flatten().filter(|e| e.path().join(".git").exists()).count())
            .unwrap_or(0)
    };
    // The folders as they're spelled on disk (~/Projects), most preferred first.
    let mut folders: Vec<(usize, PathBuf, usize)> = std::fs::read_dir(home)
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| {
                    let rank = CODE_FOLDERS
                        .iter()
                        .position(|f| e.file_name().to_string_lossy().eq_ignore_ascii_case(f))?;
                    Some((rank, e.path(), checkouts(&e.path())))
                })
                .collect()
        })
        .unwrap_or_default();
    folders.sort_by_key(|(rank, _, _)| *rank);
    if let Some((_, d, n)) = folders
        .iter()
        .find(|(_, d, _)| WorkspaceFile::find(&d.join(name)).is_some())
    {
        return FolderSuggestion {
            dir: d.join(name),
            existing: true,
            checkouts: n.saturating_sub(1),
        };
    }
    // The most checkouts; on a tie, the folder listed first.
    match folders
        .into_iter()
        .filter(|(_, _, n)| *n >= 2)
        .max_by(|a, b| a.2.cmp(&b.2).then(b.0.cmp(&a.0)))
    {
        Some((_, d, n)) => FolderSuggestion {
            dir: d.join(name),
            existing: false,
            checkouts: n,
        },
        None => FolderSuggestion {
            dir: home.join("code").join(name),
            existing: false,
            checkouts: 0,
        },
    }
}

#[derive(Deserialize)]
struct SuggestQuery {
    repo: String,
}

/// POST /workspace/check: what this machine still needs for the workspace.
async fn check_machine(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let (_, file, dir) = current(&state).await?;
    Ok(Json(
        serde_json::json!({ "checks": crate::workspace_check::run(&state, &file, &dir).await }),
    ))
}

/// GET /workspace/suggest-folder?repo=…: where joining would clone it.
async fn suggest_folder_route(Query(q): Query<SuggestQuery>) -> impl IntoResponse {
    let s = suggest_folder(&home(), &clone_candidates(&q.repo)[0]);
    Json(serde_json::json!({
        "folder": tilde(&s.dir),
        "parent": tilde(s.dir.parent().unwrap_or(&s.dir)),
        "existing": s.existing,
        "checkouts": s.checkouts,
    }))
}

#[derive(Deserialize)]
struct JoinBody {
    /// A git URL, or the path of a folder that already has the workspace file.
    repo: String,
    /// Where to clone it; see [`suggest_folder`] when unset.
    #[serde(default)]
    folder: Option<String>,
}

/// POST /workspace/join: clone the workspace and apply it.
async fn join(State(state): State<Arc<AppState>>, Json(body): Json<JoinBody>) -> Result<impl IntoResponse, ApiError> {
    let mut repo = body.repo.trim().to_string();
    if repo.is_empty() || repo.starts_with('-') {
        return Err(ApiError::bad_request("Give the workspace's git URL"));
    }
    // A folder that already has the workspace is joined where it is.
    let local = match repo.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(&repo),
    };
    let (dir, clone) = if local.is_absolute() && local.is_dir() {
        (local, false)
    } else {
        let dir = body
            .folder
            .as_deref()
            .map(|f| {
                f.strip_prefix("~/")
                    .map(|r| home().join(r))
                    .unwrap_or_else(|| PathBuf::from(f))
            })
            .unwrap_or_else(|| default_clone_dir(&repo));
        if !dir.is_absolute() {
            return Err(ApiError::bad_request("The folder must be an absolute path"));
        }
        let exists = dir.exists();
        if exists
            && WorkspaceFile::find(&dir).is_none()
            && std::fs::read_dir(&dir).map(|mut d| d.next().is_some()).unwrap_or(false)
        {
            return Err(ApiError::bad_request(format!(
                "{} already exists and isn't this workspace. Choose another folder.",
                dir.display()
            )));
        }
        let clone = !exists || WorkspaceFile::find(&dir).is_none();
        (dir, clone)
    };

    let job = JobHandle::create(
        "workspace",
        None,
        "join",
        &[
            ("clone", "Get the workspace"),
            ("network", "Create the shared network"),
            ("gateway", "Set up the gateway"),
            ("shared", "Start the shared services"),
            ("routes", "Add the routes"),
        ],
    )
    .await;
    let j = job.clone();
    tokio::spawn(async move {
        let r: Result<()> = async {
            j.start("clone").await;
            if clone {
                // A web page's address or `host/team/ws`: whichever of its
                // clone addresses works.
                let candidates = clone_candidates(&repo);
                if candidates.len() > 1 {
                    repo = reachable_repo(&j, &candidates).await?;
                }
                if let Some(parent) = dir.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut cmd = git();
                cmd.arg("clone").arg("--").arg(&repo).arg(&dir);
                run_logged(&j, cmd, &format!("git clone {repo} {}", tilde(&dir))).await?;
                j.done("clone", Some(tilde(&dir))).await;
            } else {
                j.done("clone", Some(format!("Using {}", tilde(&dir)))).await;
            }
            let file = WorkspaceFile::load(&dir)?;
            {
                let mut cfg = state.config.lock().await;
                // Joining again (or another workspace) keeps what was there
                // before the first one.
                let previous_gateway = match &cfg.workspace {
                    Some(w) => w.previous_gateway.clone(),
                    None => Some(PreviousGateway {
                        enabled: cfg.gateway.enabled,
                        domain: cfg.gateway.domain.clone(),
                        tls_mode: cfg.gateway.tls_mode.clone(),
                        custom_cert: cfg.gateway.custom_cert.clone(),
                        custom_key: cfg.gateway.custom_key.clone(),
                        title: cfg.gateway.landing.title.clone(),
                        logo: cfg.gateway.landing.logo.clone(),
                    }),
                };
                cfg.workspace = Some(WorkspaceRef {
                    repo: repo.clone(),
                    path: dir.to_string_lossy().to_string(),
                    name: file.name.clone(),
                    network: file.network.clone(),
                    setup_done: Vec::new(),
                    previous_gateway,
                    last_update: None,
                    dismissed_update: None,
                    project_paths: BTreeMap::new(),
                    clone_into: None,
                });
                cfg.save()?;
            }
            apply(&state, &j, &file, &dir).await
        }
        .await;
        match r {
            Ok(()) => j.succeed(None).await,
            Err(e) => j.fail(&e).await,
        }
    });
    Ok(accepted(job).await)
}

/// The joined workspace's folder. Only the folder: the file is read once
/// the update is in, so a broken file is fixed by updating to the fix.
async fn joined_dir(state: &AppState) -> Result<PathBuf, ApiError> {
    let ws = state
        .config
        .lock()
        .await
        .workspace
        .clone()
        .ok_or_else(|| ApiError::bad_request("No workspace joined yet"))?;
    Ok(PathBuf::from(&ws.path))
}

/// The update the user dismissed, if any.
async fn dismissed_update(state: &AppState) -> Option<String> {
    state
        .config
        .lock()
        .await
        .workspace
        .as_ref()
        .and_then(|w| w.dismissed_update.clone())
}

/// POST /workspace/update: fetch the workspace. Something new upstream
/// waits for the user to review it (the job's result has it as `pending`)
/// and nothing is applied; otherwise the workspace is applied again.
async fn update(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let dir = joined_dir(&state).await?;
    Ok(accepted(update_job(&state, dir, Bring::Fetch).await).await)
}

/// GET /workspace/update: the update waiting for review, with its diff, or
/// `{"pending": null}`.
async fn pending_update(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let dir = joined_dir(&state).await?;
    let dismissed = dismissed_update(&state).await;
    let pending = crate::workspace_review::pending(&dir).await.map(|p| {
        let mut v = serde_json::to_value(&p).unwrap_or_default();
        v["dismissed"] = serde_json::json!(dismissed.as_deref() == Some(p.sha.as_str()));
        v
    });
    Ok(Json(serde_json::json!({ "pending": pending })))
}

#[derive(Deserialize)]
struct ReviewedBody {
    /// The upstream commit the user reviewed.
    sha: String,
    /// The checkout's commit it was reviewed against.
    #[serde(default)]
    from: Option<String>,
}

/// POST /workspace/update/apply: fast-forward the workspace to the commit
/// the user reviewed (that one, not whatever upstream has now) and apply it.
async fn apply_update(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ReviewedBody>,
) -> Result<impl IntoResponse, ApiError> {
    let dir = joined_dir(&state).await?;
    let sha = body.sha.trim().to_string();
    if sha.is_empty() || sha.starts_with('-') {
        return Err(ApiError::bad_request("Give the commit to apply"));
    }
    let bring = Bring::Reviewed { sha, from: body.from };
    Ok(accepted(update_job(&state, dir, bring).await).await)
}

/// POST /workspace/update/dismiss: don't apply this update for now; its
/// banner stays hidden until a newer one arrives.
async fn dismiss_update(
    State(state): State<Arc<AppState>>,
    Json(body): Json<ReviewedBody>,
) -> Result<impl IntoResponse, ApiError> {
    let mut cfg = state.config.lock().await;
    let ws = cfg
        .workspace
        .as_mut()
        .ok_or_else(|| ApiError::bad_request("No workspace joined yet"))?;
    ws.dismissed_update = Some(body.sha.trim().to_string());
    cfg.save().map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
    Ok(Json(serde_json::json!({ "dismissed": true })))
}

/// What an update job brings into the checkout before applying it.
enum Bring {
    /// Fetch, and stop for review when upstream has something new.
    Fetch,
    /// The commit the user reviewed, fast-forwarded to.
    Reviewed { sha: String, from: Option<String> },
}

/// Bring the workspace in (see [`Bring`]) and apply it, as a job.
async fn update_job(state: &Arc<AppState>, dir: PathBuf, bring: Bring) -> JobHandle {
    let state = state.clone();
    let job = JobHandle::create(
        "workspace",
        None,
        "update",
        &[
            ("clone", "Get the latest workspace"),
            ("network", "Create the shared network"),
            ("gateway", "Set up the gateway"),
            ("shared", "Start the shared services"),
            ("routes", "Add the routes"),
        ],
    )
    .await;
    let j = job.clone();
    tokio::spawn(async move {
        let r: Result<Option<serde_json::Value>> = async {
            j.start("clone").await;
            match bring {
                Bring::Fetch if has_upstream(&dir).await => {
                    j.log("$ git fetch").await;
                    // No network: what was fetched before still counts, and
                    // the folder is applied as it is.
                    let fetched = crate::workspace_review::fetch(&dir).await;
                    if let Some(p) = crate::workspace_review::pending(&dir).await {
                        let n = p.commits.len() + p.more;
                        j.done(
                            "clone",
                            Some(format!("{n} new commit(s) to review before they're applied")),
                        )
                        .await;
                        for step in ["network", "gateway", "shared", "routes"] {
                            j.skip(step, "Waiting for the update to be reviewed").await;
                        }
                        let dismissed = dismissed_update(&state).await;
                        return Ok(Some(serde_json::json!({
                            "pending": p.summary(dismissed.as_deref() == Some(p.sha.as_str())),
                            "next": "Review the update on Orca's Workspace page and apply it there.",
                        })));
                    }
                    match fetched {
                        Ok(()) => j.done("clone", Some("Already up to date".into())).await,
                        Err(e) => {
                            let why = e.to_string();
                            let why = why.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                            j.skip(
                                "clone",
                                &format!("Couldn't fetch ({why}), so the workspace is applied as it is in its folder"),
                            )
                            .await;
                        }
                    }
                }
                Bring::Fetch => j.skip("clone", "No upstream branch: using the folder as it is").await,
                Bring::Reviewed { sha, from } => {
                    let before = head(&dir).await;
                    j.log(format!("$ git merge --ff-only {sha}")).await;
                    crate::workspace_review::fast_forward(&dir, &sha, from.as_deref()).await?;
                    let n = record_update(&state, &dir, before).await;
                    j.done(
                        "clone",
                        Some(match n {
                            0 => "Already up to date".to_string(),
                            1 => "1 new change".to_string(),
                            n => format!("{n} new changes"),
                        }),
                    )
                    .await;
                }
            }
            let file = WorkspaceFile::load(&dir)?;
            {
                let mut cfg = state.config.lock().await;
                if let Some(ws) = cfg.workspace.as_mut() {
                    ws.name = file.name.clone();
                    ws.network = file.network.clone();
                }
                cfg.save()?;
            }
            apply(&state, &j, &file, &dir).await?;
            Ok(None)
        }
        .await;
        match r {
            Ok(result) => j.succeed(result).await,
            Err(e) => j.fail(&e).await,
        }
    });
    job
}

/// Keep what an applied update brought in (since `before`) for the
/// Workspace page, and
/// say how many commits that was.
async fn record_update(state: &AppState, dir: &Path, before: Option<String>) -> usize {
    let (Some(before), Some(after)) = (before, head(dir).await) else {
        return 0;
    };
    if before == after {
        return 0;
    }
    let mut cmd = git();
    cmd.arg("-C")
        .arg(dir)
        .args(["log", "--no-merges", "--format=%s", &format!("{before}..{after}")]);
    let subjects: Vec<String> = match cmd.output().await {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().chars().take(200).collect())
            .filter(|l: &String| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let total = subjects.len().max(1);
    let mut cfg = state.config.lock().await;
    if let Some(ws) = cfg.workspace.as_mut() {
        ws.last_update = Some(WorkspaceUpdate {
            at: chrono::Utc::now().to_rfc3339(),
            more: subjects.len().saturating_sub(WorkspaceUpdate::MAX),
            commits: subjects.into_iter().take(WorkspaceUpdate::MAX).collect(),
        });
        if let Err(e) = cfg.save() {
            tracing::warn!("workspace: couldn't save what the update brought: {e}");
        }
    }
    total
}

/// Whether the checkout tracks a remote branch to pull from.
async fn has_upstream(dir: &Path) -> bool {
    let mut cmd = git();
    cmd.arg("-C")
        .arg(dir)
        .args(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]);
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    cmd.status().await.is_ok_and(|s| s.success())
}

async fn head(dir: &Path) -> Option<String> {
    let mut cmd = git();
    cmd.arg("-C").arg(dir).args(["rev-parse", "HEAD"]);
    let out = cmd.output().await.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The `origin` remote of a git checkout.
async fn origin(dir: &Path) -> Option<String> {
    let mut cmd = git();
    cmd.arg("-C").arg(dir).args(["remote", "get-url", "origin"]);
    let out = cmd.output().await.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The `origin` of the checkout in `dir`, read from `.git/config` so that
/// looking through every folder beside the projects starts no git process.
/// A worktree's `.git` is a file: it isn't a checkout of its own, and is
/// skipped.
fn checkout_origin(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(".git").join("config")).ok()?;
    let mut in_origin = false;
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            let header: String = l.chars().filter(|c| !c.is_whitespace()).collect();
            in_origin = header == "[remote\"origin\"]";
        } else if in_origin
            && let Some((k, v)) = l.split_once('=')
            && k.trim() == "url"
        {
            return Some(v.trim().to_string()).filter(|v| !v.is_empty());
        }
    }
    None
}

/// The checkouts in `roots` (one level down), with their `origin`.
fn checkouts_in(roots: &[PathBuf]) -> Vec<(PathBuf, String)> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            let Some(origin) = checkout_origin(&p) else { continue };
            let p = p.canonicalize().unwrap_or(p);
            if seen.insert(p.clone()) {
                out.push((p, origin));
            }
        }
    }
    out.sort();
    out
}

/// Where to look for checkouts: the folder projects are cloned into, and
/// the usual code folders in `home`.
fn checkout_roots(clone_root: &Path, home: &Path) -> Vec<PathBuf> {
    let mut roots = vec![clone_root.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(home) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if CODE_FOLDERS.iter().any(|f| f.eq_ignore_ascii_case(&name)) && e.path().is_dir() {
                roots.push(e.path());
            }
        }
    }
    roots
}

/// For each project that isn't where the workspace file puts it, the
/// checkouts of its repo found elsewhere on this machine (`~/projects/yarp`
/// for `onehome`). Folders already in use for a project, and the workspace's
/// own, don't count.
fn moved_checkouts(ws: &WorkspaceRef, file: &WorkspaceFile, home: &Path) -> BTreeMap<String, Vec<PathBuf>> {
    let ws_dir = PathBuf::from(&ws.path);
    let missing: Vec<&String> = file
        .projects
        .keys()
        .filter(|k| !ws.project_dir(file, k).is_dir())
        .collect();
    if missing.is_empty() {
        return BTreeMap::new();
    }
    let canon = |p: PathBuf| p.canonicalize().unwrap_or(p);
    let mut taken: Vec<PathBuf> = file.projects.keys().map(|k| canon(ws.project_dir(file, k))).collect();
    taken.push(canon(ws_dir.clone()));
    // Where this machine clones projects, and where the workspace file
    // would have: a checkout made before choosing another folder counts.
    let mut roots = checkout_roots(&ws.clone_root(file), home);
    let file_root = file.clone_root(&ws_dir);
    if !roots.contains(&file_root) {
        roots.push(file_root);
    }
    let checkouts: Vec<(PathBuf, String)> = checkouts_in(&roots)
        .into_iter()
        .filter(|(p, _)| !taken.contains(p))
        .collect();
    missing
        .into_iter()
        .filter_map(|key| {
            let repo = &file.projects[key].repo;
            let found: Vec<PathBuf> = checkouts
                .iter()
                .filter(|(_, o)| same_repo(o, repo))
                .map(|(p, _)| p.clone())
                .collect();
            (!found.is_empty()).then(|| (key.clone(), found))
        })
        .collect()
}

/// Record the projects found checked out in exactly one other folder as
/// being there, on this machine. Returns those found in several, for the
/// user to choose between.
pub(crate) async fn adopt_moved_checkouts(state: &AppState) -> BTreeMap<String, Vec<PathBuf>> {
    let Some(ws) = state.config.lock().await.workspace.clone() else {
        return BTreeMap::new();
    };
    let Ok(file) = WorkspaceFile::load(Path::new(&ws.path)) else {
        return BTreeMap::new();
    };
    let home = home();
    let found = tokio::task::spawn_blocking(move || moved_checkouts(&ws, &file, &home))
        .await
        .unwrap_or_default();
    let (one, several): (BTreeMap<_, _>, BTreeMap<_, _>) = found.into_iter().partition(|(_, f)| f.len() == 1);
    if !one.is_empty() {
        let mut cfg = state.config.lock().await;
        if let Some(w) = cfg.workspace.as_mut() {
            for (key, dirs) in one {
                tracing::info!("workspace: {key} is checked out in {}", dirs[0].display());
                w.project_paths.insert(key, dirs[0].to_string_lossy().to_string());
            }
            if let Err(e) = cfg.save() {
                tracing::warn!("workspace: could not save project folders: {e}");
            }
        }
    }
    several
}

/// Whether two git remotes name the same repository, however written:
/// `git@host:group/app.git`, `ssh://git@host:22/group/app`,
/// `https://host/group/app/`.
fn same_repo(a: &str, b: &str) -> bool {
    fn normal(url: &str) -> String {
        let mut u = url.trim().trim_end_matches('/');
        u = u.strip_suffix(".git").unwrap_or(u).trim_end_matches('/');
        let scheme = u.find("://");
        if let Some(i) = scheme {
            u = &u[i + 3..];
        }
        let u = u.rsplit_once('@').map(|(_, rest)| rest).unwrap_or(u);
        let (host, path) = match scheme {
            Some(_) => u.split_once('/').unwrap_or((u, "")),
            // scp form: host:path. A local path has no host.
            None => match u.split_once(':') {
                Some((h, p)) if !h.contains('/') => (h, p),
                _ => ("", u),
            },
        };
        // A port isn't part of which repository it is.
        let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
        format!("{host}/{}", path.trim_start_matches('/'))
    }
    normal(a) == normal(b)
}

/// Make this machine match the workspace file: network, gateway, shared
/// services, routes. Safe to run again.
async fn apply(state: &AppState, job: &JobHandle, file: &WorkspaceFile, dir: &Path) -> Result<()> {
    job.start("network").await;
    match &file.network {
        Some(net) => {
            ensure_network(state, net).await?;
            job.done("network", Some(net.clone())).await;
        }
        None => job.skip("network", "None in the workspace file").await,
    }

    job.start("gateway").await;
    // A logo that can't be used is left out, rather than stopping the rest.
    let logo = match file.gateway.as_ref().and_then(|g| g.logo.as_deref()) {
        Some(spec) => match orca_core::icons::resolve(spec, Some(dir)) {
            Ok(src) => Some(src),
            Err(e) => {
                let why = e.replacen("icon ", "gateway logo ", 1);
                tracing::warn!("workspace: {why}");
                job.log(format!("Left out the {why}")).await;
                None
            }
        },
        None => None,
    };
    let gateway = {
        let mut cfg = state.config.lock().await;
        let gw = &mut cfg.gateway;
        if let Some(g) = &file.gateway {
            if let Some(domain) = &g.domain {
                gw.domain = domain.clone();
            }
            if let Some(title) = g.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                gw.landing.title = Some(title.chars().take(120).collect());
            }
            // The workspace's logo, or none: one only ever comes from a workspace.
            gw.landing.logo = logo;
            match &g.certificate {
                Some(c) => {
                    let read = |p: &str| {
                        std::fs::read_to_string(inside(dir, p)?)
                            .with_context(|| format!("can't read the certificate file {p}"))
                    };
                    gw.custom_cert = Some(read(&c.cert)?);
                    gw.custom_key = Some(read(&c.key)?);
                    gw.tls_mode = GatewayTlsMode::Custom;
                }
                None => gw.tls_mode = GatewayTlsMode::OrcaCa,
            }
        }
        gw.enabled = true;
        cfg.save()?;
        cfg.gateway.clone()
    };
    if crate::gateway::is_running(state).await.unwrap_or(false) {
        crate::gateway::stop(state).await?;
    }
    crate::gateway::start(state, &gateway)
        .await
        .context("the gateway didn't start; is another program using ports 80 or 443?")?;
    job.done("gateway", Some(format!("*.{}", gateway.domain))).await;

    job.start("shared").await;
    match &file.shared {
        Some(shared) => {
            let compose = dir.join(&shared.compose);
            if !compose.is_file() {
                anyhow::bail!("{} doesn't exist", compose.display());
            }
            let name = shared_name(file, dir);
            let args: Vec<String> = ["-p", &name, "-f", &compose.to_string_lossy(), "up", "-d"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            crate::dev::ops::compose(state, dir, &args, Some(job))
                .await
                .and_then(|r| {
                    if r.success {
                        Ok(())
                    } else {
                        anyhow::bail!("starting the shared services failed:\n{}", r.stderr_tail)
                    }
                })?;
            // The shared stack's own orca.yaml hooks, as for any stack Orca starts.
            let compose_str = compose.to_string_lossy().to_string();
            let working_dir = compose.parent().unwrap_or(dir).to_string_lossy().to_string();
            for h in crate::api::run_stack_hooks_from(state, dir, &working_dir, Some(&compose_str), Some(&name)).await {
                if h.get("success").and_then(|v| v.as_bool()) == Some(false) {
                    job.log(format!(
                        "Hook failed: {}\n{}",
                        h.get("hook").and_then(|v| v.as_str()).unwrap_or("?"),
                        h.get("output").and_then(|v| v.as_str()).unwrap_or("").trim()
                    ))
                    .await;
                }
            }
            job.done("shared", Some(name)).await;
        }
        None => job.skip("shared", "None in the workspace file").await,
    }

    job.start("routes").await;
    let n = sync_routes(state, file).await?;
    job.done("routes", Some(format!("{n} routes"))).await;
    Ok(())
}

/// A file of the workspace, refusing one that leads outside its folder,
/// through a symlink too.
fn inside(dir: &Path, rel: &str) -> Result<PathBuf> {
    let path = dir
        .join(rel)
        .canonicalize()
        .with_context(|| format!("{rel} doesn't exist in the workspace"))?;
    let root = dir.canonicalize()?;
    if !path.starts_with(&root) {
        anyhow::bail!("{rel} leads outside the workspace folder");
    }
    Ok(path)
}

pub(crate) fn shared_name(file: &WorkspaceFile, dir: &Path) -> String {
    file.shared
        .as_ref()
        .and_then(|s| s.name.clone())
        .or_else(|| crate::folders::project_name(dir).ok())
        .unwrap_or_else(|| "workspace".into())
}

async fn ensure_network(state: &AppState, name: &str) -> Result<()> {
    let rt = state.rt().await;
    if rt.docker.inspect_network::<String>(name, None).await.is_ok() {
        return Ok(());
    }
    orca_core::network::NetworkManager::create(rt.as_ref(), name, "bridge")
        .await
        .map(|_| ())
}

/// Replace the workspace's routes with what its file says now.
async fn sync_routes(state: &AppState, file: &WorkspaceFile) -> Result<usize> {
    let domain = state.config.lock().await.gateway.domain.clone();
    let ws_dir = state
        .config
        .lock()
        .await
        .workspace
        .as_ref()
        .map(|w| PathBuf::from(&w.path));
    let to_route = |r: &WorkspaceRoute, owner: String, group: &str, icon: Option<&String>| -> Option<GatewayRoute> {
        let (host, port) = r.target()?;
        Some(GatewayRoute {
            hostname: crate::project_config::qualify_hostname(&r.hostname, &domain),
            container_name: host.to_string(),
            port,
            enabled: true,
            path: r.path.clone(),
            owner: Some(owner),
            sleeping: false,
            websocket: r.websocket,
            presentation: crate::gateway_sync::with_icon(
                RoutePresentation {
                    title: r.title.clone(),
                    description: r.description.clone(),
                    group: Some(group.to_string()),
                    icon: r.icon.clone().or_else(|| icon.cloned()),
                    ..Default::default()
                },
                ws_dir.as_deref(),
            ),
        })
    };
    let mut wanted: Vec<GatewayRoute> = file
        .routes
        .iter()
        .filter_map(|r| to_route(r, format!("{OWNER}{}", file.name), "Shared services", None))
        .collect();
    for (key, p) in &file.projects {
        wanted.extend(p.routes.iter().filter_map(|r| {
            let group = p.group.as_deref().map(str::trim).unwrap_or(key);
            to_route(r, format!("{OWNER}{}:{key}", file.name), group, p.icon.as_ref())
        }));
    }
    let wanted = merge_duplicate_routes(wanted);
    let n = wanted.len();
    // Each project's links, under the same name as its routes.
    let links: Vec<orca_core::config::StackLinkGroup> = file
        .projects
        .iter()
        .filter(|(_, p)| !p.links.is_empty())
        .map(|(key, p)| orca_core::config::StackLinkGroup {
            stack: format!("{OWNER}{}:{key}", file.name),
            group: p.group.as_deref().map(str::trim).unwrap_or(key).to_string(),
            links: p
                .links
                .iter()
                .map(|l| orca_core::config::EnvironmentLink {
                    name: l.name.clone(),
                    urls: l.urls.clone(),
                })
                .collect(),
        })
        .collect();
    {
        let mut cfg = state.config.lock().await;
        cfg.gateway.stack_links.retain(|g| !g.stack.starts_with(OWNER));
        cfg.gateway.stack_links.extend(links);
        cfg.gateway
            .routes
            .retain(|r| !r.owner.as_deref().is_some_and(|o| o.starts_with(OWNER)));
        // A hostname someone added by hand or a worktree uses stays theirs.
        let taken: std::collections::HashSet<(String, Option<String>)> = cfg
            .gateway
            .routes
            .iter()
            .map(|r| (r.hostname.clone(), r.path.clone()))
            .collect();
        cfg.gateway.routes.extend(
            wanted
                .into_iter()
                .filter(|r| !taken.contains(&(r.hostname.clone(), r.path.clone()))),
        );
        cfg.save()?;
    }
    // The running gateway gets the new routes now: its own sync only pushes
    // what labels and orca.yaml files change.
    if crate::gateway::is_running(state).await.unwrap_or(false) {
        let gateway = state.config.lock().await.gateway.clone();
        if let Err(e) = crate::gateway::apply_config(state, &gateway).await {
            tracing::warn!("workspace: couldn't update the gateway's routes: {e:#}");
        }
    }
    crate::gateway_sync::routes_changed();
    Ok(n)
}

/// One route per hostname, path and kind. A workspace file that lists the
/// same route twice gets it once; the first one's target wins. A route with
/// `websocket: true` is a different route (only WebSocket connections take
/// it), so it stays beside the plain one.
fn merge_duplicate_routes(routes: Vec<GatewayRoute>) -> Vec<GatewayRoute> {
    let mut out: Vec<GatewayRoute> = Vec::with_capacity(routes.len());
    for r in routes {
        match out
            .iter()
            .find(|o| o.hostname == r.hostname && o.path == r.path && o.websocket == r.websocket)
        {
            Some(first) => {
                if first.container_name != r.container_name || first.port != r.port {
                    tracing::warn!(
                        "workspace: {}{} is listed twice, for {}:{} and {}:{}; using the first",
                        r.hostname,
                        r.path.as_deref().unwrap_or(""),
                        first.container_name,
                        first.port,
                        r.container_name,
                        r.port
                    );
                }
            }
            None => out.push(r),
        }
    }
    out
}

/// POST /workspace/leave: forget the workspace and remove its routes. The
/// clone, projects and running services stay.
async fn leave(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let restored = {
        let mut cfg = state.config.lock().await;
        let previous = cfg.workspace.take().and_then(|w| w.previous_gateway);
        cfg.gateway
            .routes
            .retain(|r| !r.owner.as_deref().is_some_and(|o| o.starts_with(OWNER)));
        cfg.gateway.stack_links.retain(|g| !g.stack.starts_with(OWNER));
        // Put back the domain and certificate the gateway had before joining.
        if let Some(p) = &previous {
            cfg.gateway.enabled = p.enabled;
            cfg.gateway.domain = p.domain.clone();
            cfg.gateway.tls_mode = p.tls_mode.clone();
            cfg.gateway.custom_cert = p.custom_cert.clone();
            cfg.gateway.custom_key = p.custom_key.clone();
            cfg.gateway.landing.title = p.title.clone();
            cfg.gateway.landing.logo = p.logo.clone();
        }
        cfg.save().map_err(|e| anyhow::anyhow!("Failed to save config: {e}"))?;
        previous.map(|_| cfg.gateway.clone())
    };
    if let Some(gateway) = restored
        && crate::gateway::is_running(&state).await.unwrap_or(false)
    {
        crate::gateway::stop(&state).await?;
        if gateway.enabled {
            crate::gateway::start(&state, &gateway).await?;
        }
    }
    crate::gateway_sync::routes_changed();
    Ok(Json(serde_json::json!({ "left": true })))
}

/// A route's address, as the status and setup results give it.
fn page_url(r: &WorkspaceRoute, domain: &str, https_port: u16) -> String {
    let host = crate::project_config::qualify_hostname(&r.hostname, domain);
    let port = if https_port == 443 {
        String::new()
    } else {
        format!(":{https_port}")
    };
    format!(
        "https://{host}{port}{}",
        r.path.as_deref().unwrap_or("").trim_end_matches('*')
    )
}

/// A project's addresses: its routes in the workspace file, then the ones
/// its own orca.yaml defines.
fn project_urls(routes: &[WorkspaceRoute], pdir: &Path, domain: &str, https_port: u16) -> Vec<String> {
    let mut urls: Vec<String> = routes
        .iter()
        .filter(|r| is_page(r))
        .map(|r| page_url(r, domain, https_port))
        .collect();
    if let Ok(yaml) = orca_core::dev::OrcaYaml::load(pdir) {
        for g in yaml
            .gateway
            .iter()
            .filter(|g| !g.presentation.hidden && !g.hostname.contains('*'))
        {
            let r = WorkspaceRoute {
                hostname: g.hostname.replace("{domain}", domain),
                path: g.path.clone(),
                ..Default::default()
            };
            let url = page_url(&r, domain, https_port);
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
    }
    urls
}

/// The group a workspace puts the project in `dir` in, for the routes its
/// own orca.yaml defines without one.
pub(crate) fn project_group(workspace: &WorkspaceRef, dir: &Path) -> Option<String> {
    let ws_dir = PathBuf::from(&workspace.path);
    let file = WorkspaceFile::load(&ws_dir).ok()?;
    let dir = dir.canonicalize().ok()?;
    // Its group, else its key: the name its workspace routes go under.
    file.projects.iter().find_map(|(key, p)| {
        let group = p
            .group
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .unwrap_or(key);
        (workspace.project_dir(&file, key).canonicalize().ok()? == dir).then(|| group.to_string())
    })
}

/// The icon a workspace gives the project in `dir`, as the gateway keeps
/// icons, for routes the project's own orca.yaml defines without one.
pub(crate) fn project_icon(workspace: &WorkspaceRef, dir: &Path) -> Option<String> {
    let ws_dir = PathBuf::from(&workspace.path);
    let file = WorkspaceFile::load(&ws_dir).ok()?;
    let dir = dir.canonicalize().ok()?;
    file.projects.iter().find_map(|(key, p)| {
        let icon = p.icon.as_deref()?;
        (workspace.project_dir(&file, key).canonicalize().ok()? == dir)
            .then(|| orca_core::icons::resolve(icon, Some(&ws_dir)).ok())
            .flatten()
    })
}

/// Start some of the workspace's shared services (`up -d <services>`).
pub(crate) async fn start_shared_services(
    state: &AppState,
    file: &WorkspaceFile,
    dir: &Path,
    services: &[String],
) -> Result<()> {
    start_shared_services_logged(state, file, dir, services, None).await
}

async fn start_shared_services_logged(
    state: &AppState,
    file: &WorkspaceFile,
    dir: &Path,
    services: &[String],
    job: Option<&JobHandle>,
) -> Result<()> {
    let shared = file.shared.as_ref().context("the workspace has no shared services")?;
    let compose = dir.join(&shared.compose);
    let mut args: Vec<String> = vec![
        "-p".into(),
        shared_name(file, dir),
        "-f".into(),
        compose.to_string_lossy().to_string(),
        "up".into(),
        "-d".into(),
    ];
    args.extend(services.iter().cloned());
    let r = crate::dev::ops::compose(state, dir, &args, job).await?;
    if !r.success {
        anyhow::bail!("starting {} failed:\n{}", services.join(", "), r.stderr_tail);
    }
    Ok(())
}

/// The workspace's projects not cloned on this machine yet, by the owner of
/// their gateway routes, for the landing page to offer setting them up.
pub(crate) fn not_set_up(workspace: &WorkspaceRef) -> std::collections::HashMap<String, String> {
    let dir = PathBuf::from(&workspace.path);
    let Ok(file) = WorkspaceFile::load(&dir) else {
        return Default::default();
    };
    file.projects
        .keys()
        .filter(|key| !workspace.project_dir(&file, key).is_dir())
        .map(|key| (format!("{OWNER}{}:{key}", file.name), key.clone()))
        .collect()
}

/// The owner of each workspace project's routes → the project's folder.
pub(crate) fn project_dirs(workspace: &WorkspaceRef) -> std::collections::HashMap<String, PathBuf> {
    let dir = PathBuf::from(&workspace.path);
    let Ok(file) = WorkspaceFile::load(&dir) else {
        return Default::default();
    };
    file.projects
        .keys()
        .map(|key| {
            let p = workspace.project_dir(&file, key);
            (format!("{OWNER}{}:{key}", file.name), p.canonicalize().unwrap_or(p))
        })
        .collect()
}

/// A route one can open: not a hostname pattern or a WebSocket-only route.
fn is_page(r: &WorkspaceRoute) -> bool {
    !r.hostname.contains('*') && !r.websocket
}

/// Whether `docker login` was done for a registry (or a credential helper covers it).
pub(crate) fn registry_logged_in(host: &str) -> bool {
    let path = home().join(".docker").join("config.json");
    let Ok(v) = std::fs::read_to_string(path)
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).map_err(std::io::Error::other))
    else {
        return false;
    };
    let has = |k: &str| {
        v.get(k)
            .and_then(|o| o.as_object())
            .is_some_and(|o| o.keys().any(|h| h.trim_start_matches("https://").starts_with(host)))
    };
    has("auths") || has("credHelpers")
}

/// The secrets a project's `.env` needs, and which are filled.
fn secrets_of(file: &WorkspaceFile, key: &str, project_dir: &Path) -> Vec<crate::secrets::SecretInfo> {
    let Some(env) = file.projects.get(key).and_then(|p| p.env.as_ref()) else {
        return Vec::new();
    };
    let text = std::fs::read_to_string(project_dir.join(env.file())).unwrap_or_default();
    env.secrets
        .iter()
        .filter_map(|(name, reference)| {
            let r = SecretRef::parse(reference).ok()?;
            Some(crate::secrets::SecretInfo {
                name: name.clone(),
                provider: r.provider(),
                reference: reference.clone(),
                link: crate::secrets::link(&r, &file.secrets),
                filled: schema::env_value(&text, name).is_some(),
            })
        })
        .collect()
}

/// GET /workspace: the workspace and every project's state.
pub(crate) async fn status(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    let several = adopt_moved_checkouts(&state).await;
    let Some(ws) = state.config.lock().await.workspace.clone() else {
        return Ok(Json(serde_json::json!({ "joined": false })));
    };
    let dir = PathBuf::from(&ws.path);
    // Fetched from upstream and waiting for the user to apply it; its diff
    // is at GET /workspace/update.
    let pending = crate::workspace_review::pending(&dir)
        .await
        .map(|p| p.summary(ws.dismissed_update.as_deref() == Some(p.sha.as_str())));
    let file = match WorkspaceFile::load(&dir) {
        Ok(f) => f,
        Err(e) => {
            // The fix may be in the update.
            return Ok(Json(serde_json::json!({
                "joined": true, "name": ws.name, "repo": ws.repo, "path": ws.path, "error": e.to_string(),
                "pending_update": pending,
            })));
        }
    };
    let (domain, https_port, cert_expires) = {
        let cfg = state.config.lock().await;
        (
            cfg.gateway.domain.clone(),
            cfg.gateway.https_port,
            crate::gateway::custom_cert_expiry(&cfg.gateway).map(|t| t.to_rfc3339()),
        )
    };
    let url = |r: &WorkspaceRoute| page_url(r, &domain, https_port);

    let stacks = match state.rt().await.list_containers(true).await {
        Ok(c) => orca_core::compose::extract_projects(&c),
        Err(_) => Vec::new(),
    };
    let stack_in = |d: &Path| {
        let d = d.canonicalize().ok()?;
        stacks.iter().find(|s| {
            s.working_dir
                .as_deref()
                .and_then(|w| Path::new(w).canonicalize().ok())
                .as_deref()
                == Some(d.as_path())
        })
    };
    let shared_name = shared_name(&file, &dir);
    let shared_stack = stacks.iter().find(|s| s.name == shared_name);
    // An icon the workspace file sets, else one the image of the container
    // a route targets picks (by service or container name).
    let icon_of = |spec: Option<&str>, images: Vec<&str>| -> Option<String> {
        spec.and_then(|i| orca_core::icons::resolve(i, Some(&dir)).ok())
            .and_then(|i| orca_core::icons::src(&i))
            .or_else(|| {
                images
                    .into_iter()
                    .find_map(orca_core::icons::for_image)
                    .and_then(orca_core::icons::src)
            })
    };
    let shared_image = |r: &WorkspaceRoute| -> Option<&str> {
        let host = r.target()?.0;
        shared_stack?
            .services
            .iter()
            .find(|x| x.name == host || x.container_name == host)
            .map(|x| x.image.as_str())
    };
    let shared = shared_stack.map(|s| {
        let running = s.services.iter().filter(|x| x.state == ContainerState::Running).count();
        serde_json::json!({ "name": s.name, "running": running, "total": s.services.len() })
    });

    let projects: Vec<serde_json::Value> = file
        .projects
        .iter()
        .map(|(key, p)| {
            let pdir = ws.project_dir(&file, key);
            let stack = stack_in(&pdir);
            let running = stack.is_some_and(|s| s.services.iter().any(|x| x.state == ContainerState::Running));
            serde_json::json!({
                "key": key,
                "description": p.description,
                "repo": p.repo,
                "dir": pdir,
                "cloned": pdir.is_dir(),
                // A checkout of its own on this machine, not where the file puts it.
                "elsewhere": pdir != ws.default_project_dir(&file, key),
                // Several checkouts of its repo, for the user to choose from.
                "checkouts": several.get(key).cloned().unwrap_or_default(),
                "set_up": ws.setup_done.contains(key),
                "stack": stack.map(|s| s.name.clone()),
                "running": running,
                "uses": p.uses,
                "setup": p.setup,
                "start": p.start,
                "urls": project_urls(&p.routes, &pdir, &domain, https_port),
                "secrets": secrets_of(&file, key, &pdir),
                "env_file": p.env.as_ref().map(|e| e.file().to_string()),
                "group": p.group.as_deref().map(str::trim),
                "icon": icon_of(p.icon.as_deref(), stack.into_iter().flat_map(|s| s.services.iter().map(|x| x.image.as_str())).collect()),
                "worktrees": p.worktrees,
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "joined": true,
        "name": file.name,
        "description": file.description,
        "repo": ws.repo,
        "path": ws.path,
        // Where new projects are cloned, and whether this machine chose it.
        "clone_root": ws.clone_root(&file),
        "clone_root_chosen": ws.clone_into.is_some(),
        "network": file.network,
        "domain": domain,
        "certificate": if file.gateway.as_ref().is_some_and(|g| g.certificate.is_some()) { "workspace" } else { "orca" },
        "last_update": ws.last_update,
        "pending_update": pending,
        "certificate_expires": cert_expires,
        "logo": file.gateway.as_ref().and_then(|g| g.logo.as_deref())
            .and_then(|l| orca_core::icons::resolve(l, Some(&dir)).ok())
            .and_then(|l| orca_core::icons::src(&l)),
        "shared": shared,
        "shared_urls": file.routes.iter().filter(|r| is_page(r)).map(|r| serde_json::json!({
            "title": r.title.clone().unwrap_or_else(|| r.hostname.clone()),
            "url": url(r),
            "icon": icon_of(r.icon.as_deref(), shared_image(r).into_iter().collect()),
        })).collect::<Vec<_>>(),
        "registries": file.registries.iter().map(|h| serde_json::json!({ "host": h, "logged_in": registry_logged_in(h) })).collect::<Vec<_>>(),
        "secret_clis": crate::secrets::cli_status(),
        "providers": {
            "passbolt": file.secrets.passbolt.as_ref().map(|p| p.url.clone()),
            "1password": file.secrets.onepassword.is_some(),
        },
        "projects": projects,
    })))
}

#[derive(Deserialize, Default)]
struct SetupBody {
    /// Run the setup command again even if it ran before.
    #[serde(default)]
    rerun_setup: bool,
}

/// POST /workspace/projects/{key}/setup: clone, `.env`, secrets, setup
/// command, shared services, start. Stops before starting when secrets are
/// still missing, and says which.
async fn setup(
    State(state): State<Arc<AppState>>,
    UrlPath(key): UrlPath<String>,
    body: Option<Json<SetupBody>>,
) -> Result<impl IntoResponse, ApiError> {
    // An existing checkout of the repo elsewhere is used, not cloned again.
    let several = adopt_moved_checkouts(&state).await;
    let (ws, file, dir) = current(&state).await?;
    let Some(project) = file.projects.get(&key).cloned() else {
        return Err(ApiError::bad_request(format!("The workspace has no project '{key}'")));
    };
    if let Some(found) = several.get(&key) {
        let list = found.iter().map(|d| tilde(d)).collect::<Vec<_>>().join(", ");
        return Err(ApiError::bad_request(format!(
            "{} is checked out in several folders: {list}. Choose the one to use for {key} on the Workspace page, or with `orca workspace folder {key} <folder>`.",
            project.repo
        )));
    }
    let rerun = body.map(|b| b.rerun_setup).unwrap_or(false);
    let pdir = ws.project_dir(&file, &key);
    let job = JobHandle::create(
        "workspace",
        Some(&key),
        "setup",
        &[
            ("clone", "Clone the repository"),
            ("env", "Create the .env file"),
            ("secrets", "Fill in secrets"),
            ("database", "Create its database"),
            ("setup", "Run the setup command"),
            ("shared", "Start the shared services it uses"),
            ("start", "Start the project"),
        ],
    )
    .await;
    let j = job.clone();
    tokio::spawn(async move {
        let r: Result<serde_json::Value> = async {
            j.start("clone").await;
            if pdir.is_dir() {
                // Only the project's own checkout: a folder of the same
                // name may hold something else entirely.
                match origin(&pdir).await {
                    Some(o) if same_repo(&o, &project.repo) => {}
                    Some(o) => anyhow::bail!(
                        "{} is a checkout of {o}, not of {}. Move that folder, or give the project a `path:` in the workspace file.",
                        tilde(&pdir),
                        project.repo
                    ),
                    None => anyhow::bail!(
                        "{} already exists but isn't a git checkout of {}. Move it aside, or give the project a `path:` in the workspace file.",
                        tilde(&pdir),
                        project.repo
                    ),
                }
                j.done("clone", Some(format!("Already in {}", tilde(&pdir)))).await;
            } else {
                if let Some(parent) = pdir.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut cmd = git();
                cmd.arg("clone");
                if let Some(b) = &project.branch {
                    cmd.args(["--branch", b]);
                }
                cmd.arg("--").arg(&project.repo).arg(&pdir);
                run_logged(&j, cmd, &format!("git clone {} {}", project.repo, tilde(&pdir))).await?;
                j.done("clone", Some(tilde(&pdir))).await;
            }

            j.start("env").await;
            let mut missing: Vec<String> = Vec::new();
            // Shown with the result too, not only in the log.
            let mut warnings: Vec<String> = Vec::new();
            match &project.env {
                Some(env) => {
                    let target = pdir.join(env.file());
                    if !target.exists() {
                        let text = match &env.from {
                            Some(from) => std::fs::read_to_string(pdir.join(from))
                                .with_context(|| format!("{from} doesn't exist"))?,
                            None => String::new(),
                        };
                        write_private(&target, &text)?;
                        j.done(
                            "env",
                            Some(format!(
                                "Created {} from {}",
                                env.file(),
                                env.from.as_deref().unwrap_or("nothing")
                            )),
                        )
                        .await;
                    } else {
                        j.done("env", Some(format!("{} already exists", env.file()))).await;
                    }
                    if !git_ignored(&pdir, env.file()).await {
                        let w = format!(
                            "{} isn't in .gitignore; don't commit it, it will hold secrets.",
                            env.file()
                        );
                        j.log(format!("Warning: {w}")).await;
                        warnings.push(w);
                    }

                    j.start("secrets").await;
                    let (filled, failed) = fill_secrets(&file, &key, &pdir).await?;
                    for (name, why) in &failed {
                        j.log(format!("{name}: {why}")).await;
                        warnings.push(format!("{name} couldn't be fetched: {why}"));
                    }
                    missing = secrets_of(&file, &key, &pdir)
                        .into_iter()
                        .filter(|s| !s.filled)
                        .map(|s| s.name)
                        .collect();
                    if missing.is_empty() {
                        j.done(
                            "secrets",
                            Some(if filled.is_empty() {
                                "All filled in".into()
                            } else {
                                format!("Filled in {}", filled.join(", "))
                            }),
                        )
                        .await;
                    } else {
                        j.skip("secrets", &format!("Fill in by hand: {}", missing.join(", ")))
                            .await;
                    }
                }
                None => {
                    j.skip("env", "None in the workspace file").await;
                    j.skip("secrets", "None needed").await;
                }
            }
            if !missing.is_empty() {
                for step in ["database", "setup", "shared", "start"] {
                    j.skip(step, "Waiting for the missing secrets").await;
                }
                return Ok(serde_json::json!({ "missing_secrets": missing, "warnings": warnings }));
            }

            // Before its setup command, which may run migrations.
            j.start("database").await;
            let name = crate::folders::project_name(&pdir)?;
            let plans = crate::databases::plan(&state, &name, &pdir).await;
            if plans.is_empty() {
                j.skip("database", "Its orca.yaml requires none").await;
            } else {
                let jl = j.clone();
                let rt = tokio::runtime::Handle::current();
                crate::databases::prepare(&state, &name, &pdir, None, &move |m| {
                    let jl = jl.clone();
                    rt.spawn(async move { jl.log(m).await });
                })
                .await?;
                let summary: Vec<String> = plans
                    .iter()
                    .map(|p| match p {
                        Ok(p) => format!("{} on {}", p.database, crate::databases::describe(&p.source)),
                        Err(e) => e.clone(),
                    })
                    .collect();
                j.done("database", Some(summary.join("; "))).await;
            }

            j.start("setup").await;
            let done_before = state
                .config
                .lock()
                .await
                .workspace
                .as_ref()
                .is_some_and(|w| w.setup_done.contains(&key));
            match &project.setup {
                Some(cmd) if !done_before || rerun => {
                    run_logged(&j, shell(cmd, &pdir), cmd).await?;
                    let mut cfg = state.config.lock().await;
                    if let Some(ws) = cfg.workspace.as_mut()
                        && !ws.setup_done.contains(&key)
                    {
                        ws.setup_done.push(key.clone());
                    }
                    cfg.save()?;
                    j.done("setup", None).await;
                }
                Some(_) => j.skip("setup", "Ran before").await,
                None => j.skip("setup", "None in the workspace file").await,
            }

            j.start("shared").await;
            match (&file.shared, project.uses.is_empty()) {
                (Some(_), false) => {
                    start_shared_services_logged(&state, &file, &dir, &project.uses, Some(&j)).await?;
                    j.done("shared", Some(project.uses.join(", "))).await;
                }
                _ => j.skip("shared", "Uses none").await,
            }

            j.start("start").await;
            let stack = match start_of(&project) {
                Some(cmd) => start_with_command(&state, Some(&j), &cmd, &pdir).await?,
                None => crate::api::deploy_folder(&state, &pdir).await?,
            };
            if project.worktrees {
                let _ = crate::agent::api(
                    &state,
                    "POST",
                    "/dev/projects",
                    Some(serde_json::json!({ "path": pdir })),
                )
                .await;
            }
            j.done("start", Some(stack.clone())).await;
            let (domain, https_port) = {
                let cfg = state.config.lock().await;
                (cfg.gateway.domain.clone(), cfg.gateway.https_port)
            };
            let urls = project_urls(&project.routes, &pdir, &domain, https_port);
            Ok(serde_json::json!({ "stack": stack, "urls": urls, "dir": pdir, "warnings": warnings }))
        }
        .await;
        match r {
            Ok(v) => j.succeed(Some(v)).await,
            Err(e) => j.fail(&e).await,
        }
    });
    Ok(accepted(job).await)
}

/// A project's `start:` command, trimmed; None when it has none (or a blank one).
fn start_of(project: &schema::WorkspaceProject) -> Option<String> {
    project
        .start
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(String::from)
}

/// The `start:` command of the joined workspace's project whose folder is
/// `dir`, if it has one: every place Orca starts that folder's stack (the
/// stack page, the landing page, Open folder, the MCP tools, the Workspace
/// page) runs it in place of `docker compose up -d`, as the project's
/// compose file may only work with what that command sets (`just up`
/// exporting the image name).
///
/// Only the project's own folder counts, not a stack in a subfolder of it:
/// a `.docker/compose.tooling.yml` stack is another compose project that
/// `just up` doesn't start.
pub(crate) async fn start_command_for(state: &AppState, dir: &Path) -> Option<String> {
    let ws = state.config.lock().await.workspace.clone()?;
    let file = WorkspaceFile::load(Path::new(&ws.path)).ok()?;
    start_command_in(&ws, &file, dir)
}

fn start_command_in(ws: &WorkspaceRef, file: &WorkspaceFile, dir: &Path) -> Option<String> {
    let here = dir.canonicalize().ok()?;
    file.projects
        .iter()
        .find(|(key, _)| ws.project_dir(file, key).canonicalize().ok().as_deref() == Some(here.as_path()))
        .and_then(|(_, p)| start_of(p))
}

/// Run a project's `start:` command in `pdir`, aimed at Orca's engine, as
/// compose's own up would be run: the output of compose up, for the stack
/// page, landing page and MCP tools that started it. `profiles`, the stack's
/// remembered compose profiles, go to it as `COMPOSE_PROFILES`, which compose
/// reads unless the recipe passes `--profile` itself. Lines go to `job`'s
/// log when there is one, else the daemon's.
pub(crate) async fn run_start_command(
    state: &AppState,
    job: Option<&JobHandle>,
    command: &str,
    pdir: &Path,
    profiles: Option<&[String]>,
) -> Result<orca_core::compose::ComposeOutput> {
    let mut cmd = shell(command, pdir);
    // Windows' docker.exe reaches Orca's engine through its own pipe.
    if !cfg!(windows)
        && let Some(host) = state.rt().await.host.clone()
    {
        let podman = state.rt().await.detect_runtime().await == orca_core::runtime::RuntimeKind::Podman;
        cmd.env(if podman { "CONTAINER_HOST" } else { "DOCKER_HOST" }, host);
    }
    if let Some(p) = profiles {
        cmd.env("COMPOSE_PROFILES", p.join(","));
    }
    let (code, tail) = run_command(job, cmd, command).await?;
    crate::gateway_sync::routes_changed();
    Ok(orca_core::compose::ComposeOutput {
        success: code == 0,
        stdout: String::new(),
        stderr: if code == 0 {
            tail
        } else {
            failed_message(command, &tail)
        },
        exit_code: code,
    })
}

/// Start (or, with `restart`, stop and start) a stack that is a workspace
/// project with a `start:` command through that command, for the stack
/// list's start and restart buttons. None when it isn't one: those start
/// and restart its containers themselves. A restart stops the running
/// containers first (they and their volumes stay), then runs the command,
/// which brings them up again with whatever it sets.
pub(crate) async fn start_by_command(
    state: &AppState,
    stack: &orca_core::compose::ComposeProject,
    restart: bool,
) -> Option<std::result::Result<(), ApiError>> {
    let dir = stack.working_dir.as_deref()?;
    start_command_for(state, Path::new(dir)).await?;
    let name = &stack.name;
    Some(
        async {
            if restart {
                for service in &stack.services {
                    if service.state == ContainerState::Running {
                        state.rt().await.stop_container(&service.container_id, 10).await?;
                    }
                }
            }
            let out = crate::stack_profiles::up(state, name, dir, stack.config_file.as_deref()).await?;
            if !out.success {
                let what = if restart { "Restarting" } else { "Starting" };
                return Err(ApiError::bad_request(format!("{what} {name} failed:\n{}", out.stderr)));
            }
            Ok(())
        }
        .await,
    )
}

/// Start a project with the workspace file's `start:` command (`just up`),
/// then run its orca.yaml hooks as Orca's own start would. Returns the stack
/// it started: the one whose folder is the project's, whatever the command
/// named it.
async fn start_with_command(state: &AppState, job: Option<&JobHandle>, command: &str, pdir: &Path) -> Result<String> {
    let profiles = match crate::folders::stack_name(state, pdir).await {
        Ok(name) => state.config.lock().await.stack_profiles.get(&name).cloned(),
        Err(_) => None,
    };
    let out = run_start_command(state, job, command, pdir, profiles.as_deref()).await?;
    if !out.success {
        anyhow::bail!("{}", out.stderr);
    }
    let stacks = match state.rt().await.list_containers(true).await {
        Ok(c) => orca_core::compose::extract_projects(&c),
        Err(_) => Vec::new(),
    };
    let here = pdir.canonicalize().unwrap_or_else(|_| pdir.to_path_buf());
    let stack = stacks.into_iter().find(|s| {
        s.working_dir
            .as_deref()
            .and_then(|w| Path::new(w).canonicalize().ok())
            .is_some_and(|w| w == here)
    });
    let Some(stack) = stack else {
        anyhow::bail!(
            "`{command}` finished, but no containers were started from {}",
            tilde(pdir)
        );
    };
    let dir = pdir.to_string_lossy().to_string();
    for h in crate::api::run_stack_hooks(state, &dir, stack.config_file.as_deref()).await {
        if h.get("success").and_then(|v| v.as_bool()) == Some(false) {
            anyhow::bail!(
                "setup hook '{}' failed: {}",
                h.get("hook").and_then(|v| v.as_str()).unwrap_or("?"),
                h.get("output").and_then(|v| v.as_str()).unwrap_or("").trim()
            );
        }
    }
    Ok(stack.name)
}

async fn git_ignored(dir: &Path, file: &str) -> bool {
    let mut cmd = git();
    cmd.arg("-C").arg(dir).args(["check-ignore", "-q", "--", file]);
    cmd.status().await.map(|s| s.success()).unwrap_or(false)
}

/// Fetch every unfilled secret whose provider's CLI is here; write them to
/// the project's `.env`. Returns (filled, [(name, why not)]).
async fn fill_secrets(file: &WorkspaceFile, key: &str, pdir: &Path) -> Result<(Vec<String>, Vec<(String, String)>)> {
    let Some(env) = file.projects.get(key).and_then(|p| p.env.as_ref()) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let clis = crate::secrets::cli_status();
    let mut values = BTreeMap::new();
    let mut failed = Vec::new();
    for s in secrets_of(file, key, pdir).into_iter().filter(|s| !s.filled) {
        let Ok(r) = SecretRef::parse(&s.reference) else {
            continue;
        };
        let ready = match r {
            SecretRef::Passbolt(_) => clis.passbolt,
            SecretRef::OnePassword(_) => clis.onepassword,
        };
        if !ready {
            continue;
        }
        match crate::secrets::fetch(&r, &file.secrets).await {
            Ok(v) if v.trim_end_matches(['\r', '\n']).contains('\n') => failed.push((
                s.name.clone(),
                "it has several lines; a .env value must be one line".into(),
            )),
            Ok(v) if !v.is_empty() => {
                values.insert(s.name.clone(), v.trim_end_matches(['\r', '\n']).to_string());
            }
            Ok(_) => failed.push((s.name.clone(), "empty in the secret manager".into())),
            Err(e) => failed.push((s.name.clone(), e.to_string())),
        }
    }
    if !values.is_empty() {
        write_env(&pdir.join(env.file()), &values)?;
    }
    Ok((values.into_keys().collect(), failed))
}

fn write_env(path: &Path, values: &BTreeMap<String, String>) -> Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let new = schema::set_env_values(&text, values);
    let tmp = path.with_extension("orca-tmp");
    write_private(&tmp, &new)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Write a file only its owner can read (mode 600): it holds, or will
/// hold, secrets. A file that was already there is narrowed to 600 too.
pub(crate) fn write_private(path: &Path, text: impl AsRef<[u8]>) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    // `mode` applies only when the file is created: narrow one that was
    // already there (a left-over temporary file, say) before writing to it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(text.as_ref())?;
    Ok(())
}

#[derive(Deserialize)]
struct EnvBody {
    values: BTreeMap<String, String>,
}

/// PUT /workspace/projects/{key}/env: fill in secrets by hand. Only the
/// variables the workspace lists as secrets can be set this way.
async fn set_env(
    State(state): State<Arc<AppState>>,
    UrlPath(key): UrlPath<String>,
    Json(body): Json<EnvBody>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, file, _) = current(&state).await?;
    let env = file
        .projects
        .get(&key)
        .and_then(|p| p.env.clone())
        .ok_or_else(|| ApiError::bad_request(format!("'{key}' has no env in the workspace file")))?;
    if let Some(bad) = body.values.keys().find(|k| !env.secrets.contains_key(*k)) {
        return Err(ApiError::bad_request(format!("{bad} isn't one of {key}'s secrets")));
    }
    let values: BTreeMap<String, String> = body.values.into_iter().filter(|(_, v)| !v.is_empty()).collect();
    if values.values().any(|v| v.contains('\n')) {
        return Err(ApiError::bad_request("A value can't span several lines"));
    }
    let pdir = ws.project_dir(&file, &key);
    if !pdir.is_dir() {
        return Err(ApiError::bad_request(format!("'{key}' isn't cloned yet")));
    }
    write_env(&pdir.join(env.file()), &values).map_err(|e| anyhow::anyhow!("Could not write {}: {e}", env.file()))?;
    Ok(Json(serde_json::json!({ "secrets": secrets_of(&file, &key, &pdir) })))
}

/// POST /workspace/projects/{key}/secrets: fill in what the secret
/// managers' CLIs on this machine can fetch.
async fn fetch_secrets(
    State(state): State<Arc<AppState>>,
    UrlPath(key): UrlPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let (ws, file, _) = current(&state).await?;
    let pdir = ws.project_dir(&file, &key);
    let (filled, failed) = fill_secrets(&file, &key, &pdir).await?;
    Ok(Json(serde_json::json!({
        "filled": filled,
        "failed": failed.into_iter().map(|(n, e)| serde_json::json!({ "name": n, "error": e })).collect::<Vec<_>>(),
        "secrets": secrets_of(&file, &key, &pdir),
    })))
}

#[derive(Deserialize)]
struct FolderBody {
    /// The checkout to use; none to go back to where the workspace file
    /// puts the project.
    path: Option<String>,
}

/// PUT /workspace/projects/{key}/folder: use an existing checkout of the
/// project's repo on this machine, wherever it is and whatever its name.
async fn set_folder(
    State(state): State<Arc<AppState>>,
    UrlPath(key): UrlPath<String>,
    Json(body): Json<FolderBody>,
) -> Result<impl IntoResponse, ApiError> {
    let (_, file, _) = current(&state).await?;
    let Some(project) = file.projects.get(&key) else {
        return Err(ApiError::bad_request(format!("The workspace has no project '{key}'")));
    };
    let chosen = match body.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        None => None,
        Some(p) => {
            let dir = match p.strip_prefix("~/") {
                Some(rest) => home().join(rest),
                None => PathBuf::from(p),
            };
            if !dir.is_absolute() || !dir.is_dir() {
                return Err(ApiError::bad_request(format!("{p} isn't a folder")));
            }
            match origin(&dir).await {
                Some(o) if same_repo(&o, &project.repo) => {}
                Some(o) => {
                    return Err(ApiError::bad_request(format!(
                        "{p} is a checkout of {o}, not of {}",
                        project.repo
                    )));
                }
                None => {
                    return Err(ApiError::bad_request(format!(
                        "{p} isn't a git checkout of {}",
                        project.repo
                    )));
                }
            }
            Some(dir.canonicalize().unwrap_or(dir))
        }
    };
    {
        let mut cfg = state.config.lock().await;
        let Some(ws) = cfg.workspace.as_mut() else {
            return Err(ApiError::bad_request("No workspace joined yet"));
        };
        match &chosen {
            Some(d) => ws.project_paths.insert(key.clone(), d.to_string_lossy().to_string()),
            None => ws.project_paths.remove(&key),
        };
        cfg.save()
            .map_err(|e| anyhow::anyhow!("Could not save the config: {e}"))?;
    }
    let (ws, file, _) = current(&state).await?;
    Ok(Json(serde_json::json!({ "dir": ws.project_dir(&file, &key) })))
}

/// PUT /workspace/clone-into: where this machine clones the workspace's
/// projects, in place of the folder the workspace file names; no path goes
/// back to the file's. Projects already cloned stay where they are.
async fn set_clone_into(
    State(state): State<Arc<AppState>>,
    Json(body): Json<FolderBody>,
) -> Result<impl IntoResponse, ApiError> {
    let chosen = match body.path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        None => None,
        Some(p) => {
            let dir = match p.strip_prefix("~/") {
                Some(rest) => home().join(rest),
                None => PathBuf::from(p),
            };
            if !dir.is_absolute() || !dir.is_dir() {
                return Err(ApiError::bad_request(format!("{p} isn't a folder")));
            }
            Some(dir.canonicalize().unwrap_or(dir))
        }
    };
    {
        let mut cfg = state.config.lock().await;
        let Some(ws) = cfg.workspace.as_mut() else {
            return Err(ApiError::bad_request("No workspace joined yet"));
        };
        ws.clone_into = chosen.map(|d| d.to_string_lossy().to_string());
        cfg.save()
            .map_err(|e| anyhow::anyhow!("Could not save the config: {e}"))?;
    }
    // Checkouts already in the new folder are picked up, under any name.
    adopt_moved_checkouts(&state).await;
    let (ws, file, _) = current(&state).await?;
    Ok(Json(serde_json::json!({ "clone_root": ws.clone_root(&file) })))
}

#[derive(Deserialize)]
struct ImportBody {
    text: String,
    #[serde(default)]
    domain: Option<String>,
}

/// POST /workspace/import-haproxy: routes for the workspace file from an
/// HAProxy config, such as a shared dev proxy's, as YAML to paste.
async fn import_haproxy(Json(body): Json<ImportBody>) -> Result<impl IntoResponse, ApiError> {
    let import = schema::routes_from_haproxy(&body.text, body.domain.as_deref());
    let mut yaml = serde_yaml::to_string(&serde_json::json!({ "routes": import.routes })).unwrap_or_default();
    if !import.skipped.is_empty() {
        yaml.push_str("\n# Not imported: these rules need a look by hand (WebSocket special cases,\n# hostname patterns, several conditions).\n");
        for line in &import.skipped {
            yaml.push_str(&format!("#   {line}\n"));
        }
    }
    Ok(Json(
        serde_json::json!({ "routes": import.routes, "skipped": import.skipped, "yaml": yaml }),
    ))
}

/// At startup: fetch a joined workspace and refresh its routes. What
/// upstream brought waits for the user to review and apply it (see
/// `workspace_review`): nothing fetched is run or applied here.
pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        let Some(ws) = state.config.lock().await.workspace.clone() else {
            return;
        };
        let dir = PathBuf::from(&ws.path);
        if has_upstream(&dir).await {
            if let Err(e) = crate::workspace_review::fetch(&dir).await {
                tracing::info!("workspace: git fetch skipped: {e}");
            }
            if let Some(p) = crate::workspace_review::pending(&dir).await {
                tracing::info!(
                    "workspace: an update ({}) is waiting to be reviewed on the Workspace page",
                    &p.sha[..p.sha.len().min(12)]
                );
            }
        }
        adopt_moved_checkouts(&state).await;
        match WorkspaceFile::load(&dir) {
            Ok(file) => {
                if let Err(e) = sync_routes(&state, &file).await {
                    tracing::warn!("workspace: routes not updated: {e}");
                }
            }
            Err(e) => tracing::warn!("workspace: {e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    fn checkout(dir: &Path, origin: &str) {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(
            dir.join(".git/config"),
            format!(
                "[core]\n\tbare = false\n[remote \"upstream\"]\n\turl = git@git.example.com:fork/other.git\n[remote \"origin\"]\n\turl = {origin}\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n"
            ),
        )
        .unwrap();
    }

    fn joined(ws_dir: &Path) -> (orca_core::config::WorkspaceRef, orca_core::workspace::WorkspaceFile) {
        let text = "name: team\nprojects:\n  onehome: { repo: git@git.example.com:team/yarp.git }\n  crm: { repo: git@git.example.com:team/crm.git }\n";
        std::fs::create_dir_all(ws_dir).unwrap();
        std::fs::write(ws_dir.join("orca-workspace.yaml"), text).unwrap();
        let ws = orca_core::config::WorkspaceRef {
            repo: "git@git.example.com:team/workspace.git".into(),
            path: ws_dir.to_string_lossy().to_string(),
            name: "team".into(),
            network: None,
            setup_done: Vec::new(),
            previous_gateway: None,
            last_update: None,
            dismissed_update: None,
            project_paths: Default::default(),
            clone_into: None,
        };
        (ws, orca_core::workspace::WorkspaceFile::load(ws_dir).unwrap())
    }

    #[test]
    fn start_command_is_the_project_whose_folder_it_is() {
        let home = tempfile::tempdir().unwrap();
        let ws_dir = home.path().join("workspace");
        let (mut ws, _) = joined(&ws_dir);
        std::fs::write(
            ws_dir.join("orca-workspace.yaml"),
            "name: team\nprojects:\n  crm: { repo: git@x:team/crm.git, start: '  just up  ' }\n  web: { repo: git@x:team/web.git }\n  blank: { repo: git@x:team/blank.git, start: ' ' }\n",
        )
        .unwrap();
        let file = orca_core::workspace::WorkspaceFile::load(&ws_dir).unwrap();
        for key in ["crm", "web", "blank"] {
            let d = home.path().join("code").join(key);
            std::fs::create_dir_all(d.join(".docker")).unwrap();
            ws.project_paths.insert(key.into(), d.to_string_lossy().to_string());
        }
        let crm = home.path().join("code/crm");
        assert_eq!(super::start_command_in(&ws, &file, &crm).as_deref(), Some("just up"));
        // The same folder written another way.
        assert_eq!(
            super::start_command_in(&ws, &file, &crm.join(".docker/..")).as_deref(),
            Some("just up")
        );
        // A stack in a subfolder is another compose project.
        assert_eq!(super::start_command_in(&ws, &file, &crm.join(".docker")), None);
        assert_eq!(super::start_command_in(&ws, &file, &home.path().join("code/web")), None);
        assert_eq!(
            super::start_command_in(&ws, &file, &home.path().join("code/blank")),
            None
        );
        assert_eq!(
            super::start_command_in(&ws, &file, &home.path().join("elsewhere")),
            None
        );
    }

    #[test]
    fn a_checkout_under_another_name_is_found() {
        let home = tempfile::tempdir().unwrap();
        let code = home.path().join("code");
        let (mut ws, file) = joined(&code.join("workspace"));
        // onehome's repo as `yarp`, written another way; a worktree of it,
        // and a checkout of something else.
        checkout(&code.join("yarp"), "https://git.example.com/team/yarp");
        std::fs::create_dir_all(code.join("yarp-wt")).unwrap();
        std::fs::write(code.join("yarp-wt/.git"), "gitdir: ../yarp/.git/worktrees/wt\n").unwrap();
        checkout(&code.join("shop"), "git@git.example.com:team/shop.git");
        assert_eq!(super::checkout_origin(&code.join("yarp-wt")), None);

        let found = super::moved_checkouts(&ws, &file, home.path());
        let yarp = code.join("yarp").canonicalize().unwrap();
        assert_eq!(found.get("onehome"), Some(&vec![yarp.clone()]));
        assert!(!found.contains_key("crm"));

        // Once recorded, it's the project's folder, and nothing is looked for.
        ws.project_paths
            .insert("onehome".into(), yarp.to_string_lossy().to_string());
        assert_eq!(ws.project_dir(&file, "onehome"), yarp);
        assert!(super::moved_checkouts(&ws, &file, home.path()).is_empty());
        // A recorded folder that's gone falls back to the file's.
        std::fs::remove_dir_all(&yarp).unwrap();
        assert_eq!(ws.project_dir(&file, "onehome"), code.join("onehome"));
    }

    #[test]
    fn this_machine_clones_into_a_folder_of_its_own() {
        let home = tempfile::tempdir().unwrap();
        let code = home.path().join("code");
        let volume = tempfile::tempdir().unwrap();
        let (mut ws, file) = joined(&code.join("workspace"));
        ws.clone_into = Some(volume.path().to_string_lossy().to_string());
        assert_eq!(ws.clone_root(&file), volume.path());
        assert_eq!(ws.project_dir(&file, "crm"), volume.path().join("crm"));
        // A checkout on the volume under another name, and one made in the
        // workspace file's folder before the change, are both found.
        checkout(&volume.path().join("yarp"), "git@git.example.com:team/yarp.git");
        checkout(&code.join("crm"), "git@git.example.com:team/crm.git");
        let found = super::moved_checkouts(&ws, &file, home.path());
        assert_eq!(
            found.get("onehome"),
            Some(&vec![volume.path().join("yarp").canonicalize().unwrap()])
        );
        assert_eq!(found.get("crm"), Some(&vec![code.join("crm").canonicalize().unwrap()]));
    }

    #[test]
    fn a_project_in_its_own_folder_or_checked_out_twice() {
        let home = tempfile::tempdir().unwrap();
        let code = home.path().join("code");
        let (ws, file) = joined(&code.join("workspace"));
        // crm where the file puts it: not looked for, and its folder isn't
        // offered for another project.
        checkout(&code.join("crm"), "git@git.example.com:team/crm.git");
        checkout(&code.join("yarp"), "git@git.example.com:team/yarp.git");
        checkout(
            &home.path().join("Projects/onehome-old"),
            "git@git.example.com:team/yarp.git",
        );
        let found = super::moved_checkouts(&ws, &file, home.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found["onehome"].len(), 2);
    }

    #[test]
    fn a_route_listed_twice_is_one_route() {
        let route = |host: &str, port: u16, websocket: bool| orca_core::config::GatewayRoute {
            hostname: host.into(),
            container_name: "assistant".into(),
            port,
            enabled: true,
            path: None,
            owner: Some("workspace:team:ai".into()),
            sleeping: false,
            websocket,
            presentation: Default::default(),
        };
        let merged = super::merge_duplicate_routes(vec![
            route("*-ai.example.dev", 8090, false),
            route("*-ai.example.dev", 8090, false),
            route("*-ai.example.dev", 8090, true),
            route("*-mcp.example.dev", 8080, false),
        ]);
        // The plain route once, the WebSocket-only one beside it.
        assert_eq!(merged.len(), 3);
        assert!(!merged[0].websocket);
        assert!(merged[1].websocket);
        assert_eq!(merged[2].hostname, "*-mcp.example.dev");
    }

    #[test]
    fn clone_addresses_for_what_was_typed() {
        let c = super::clone_candidates;
        let both = vec![
            "git@git.example.com:team/dev-workspace.git".to_string(),
            "https://git.example.com/team/dev-workspace.git".to_string(),
        ];
        // Clone addresses and folders as given.
        for given in [
            "git@git.example.com:team/dev-workspace.git",
            "ssh://git@git.example.com/team/dev-workspace.git",
            "https://git.example.com/team/dev-workspace.git",
            "/Users/me/code/dev-workspace",
            "~/code/dev-workspace",
            "team/dev-workspace",
        ] {
            assert_eq!(c(given), vec![given.to_string()], "{given}");
        }
        // The browser's address, or host/path.
        assert_eq!(c("git.example.com/team/dev-workspace"), both);
        assert_eq!(c("https://git.example.com/team/dev-workspace"), both);
        assert_eq!(c(" https://git.example.com/team/dev-workspace/ "), both);
        assert_eq!(
            c("https://git.example.com/team/dev-workspace/-/tree/main?ref_type=heads"),
            both
        );
        assert_eq!(
            c("https://github.com/team/dev-workspace/blob/main/README.md#top"),
            vec![
                "git@github.com:team/dev-workspace.git".to_string(),
                "https://github.com/team/dev-workspace.git".to_string(),
            ]
        );
        // Subgroups, and a web port SSH can't use.
        assert_eq!(
            c("git.example.com/cio/services/messenger")[0],
            "git@git.example.com:cio/services/messenger.git"
        );
        assert_eq!(
            c("https://git.example.com:8443/team/ws"),
            vec!["https://git.example.com:8443/team/ws.git".to_string()]
        );
    }

    #[test]
    fn clone_folder_from_repo_url() {
        let home = tempfile::tempdir().unwrap();
        let s = |repo: &str| super::suggest_folder(home.path(), repo).dir;
        assert_eq!(
            s("git@git.example.com:devops/dev-workspace.git"),
            home.path().join("code/dev-workspace")
        );
        assert_eq!(s("https://git.example.com/a/b/"), home.path().join("code/b"));
    }

    #[test]
    fn clone_folder_follows_the_checkouts() {
        let home = tempfile::tempdir().unwrap();
        let repo = "git@git.example.com:team/dev-workspace.git";
        let checkouts = |dir: &str, n: usize| {
            for i in 0..n {
                std::fs::create_dir_all(home.path().join(dir).join(format!("app{i}/.git"))).unwrap();
            }
        };
        // One stray checkout isn't a code folder.
        checkouts("src", 1);
        assert_eq!(
            super::suggest_folder(home.path(), repo).dir,
            home.path().join("code/dev-workspace")
        );

        checkouts("projects", 3);
        checkouts("code", 2);
        let s = super::suggest_folder(home.path(), repo);
        assert_eq!(
            (s.dir, s.existing, s.checkouts),
            (home.path().join("projects/dev-workspace"), false, 3)
        );

        // A copy of the workspace already there is joined where it is.
        let ws = home.path().join("code/dev-workspace");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join("orca-workspace.yaml"), "name: Dev\n").unwrap();
        let s = super::suggest_folder(home.path(), repo);
        assert_eq!((s.dir, s.existing, s.checkouts), (ws, true, 2));
    }
}

#[test]
fn remotes_are_the_same_repo_however_written() {
    let r = "git@git.acme.dev:crm/onecrm.git";
    assert!(same_repo(r, "ssh://git@git.acme.dev/crm/onecrm"));
    assert!(same_repo(r, "ssh://git@Git.Acme.dev:22/crm/onecrm.git/"));
    assert!(same_repo(r, "https://git.acme.dev/crm/onecrm"));
    assert!(same_repo(r, "https://user:token@git.acme.dev/crm/onecrm.git"));
    assert!(!same_repo(r, "git@git.acme.dev:crm/other.git"));
    assert!(!same_repo(r, "git@github.com:crm/onecrm.git"));
    assert!(same_repo("/srv/git/shop", "/srv/git/shop.git"));
}
