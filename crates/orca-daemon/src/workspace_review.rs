//! Workspace updates wait for the user. A joined workspace runs what its
//! repository says (the shared services' compose, hooks, projects' `setup:`
//! and `start:` commands, the gateway's certificate), so whoever can push to
//! it could run code on every teammate's machine. Orca therefore only
//! fetches: what upstream has beyond the checkout's commit is a pending
//! update, shown with its commits and diff, and the checkout moves only when
//! the user applies that exact commit. Commits made in the checkout itself
//! are the user's own, so they count as reviewed.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::workspace::git;

/// The diff shown of one file, at most.
const FILE_DIFF_MAX: usize = 64 * 1024;
/// The whole diff shown, at most.
const DIFF_MAX: usize = 256 * 1024;
/// `git diff --stat`, at most.
const STAT_MAX: usize = 16 * 1024;
/// Commits listed, at most.
const COMMITS_MAX: usize = 50;
/// Files whose diff is looked at, at most.
const FILES_MAX: usize = 300;

/// An update fetched from the workspace's upstream that isn't applied yet.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PendingUpdate {
    /// The upstream commit it brings the checkout to.
    pub sha: String,
    /// The checkout's commit, as reviewed against.
    pub from: String,
    /// `git log --oneline` of what's new, with authors; newest first, at
    /// most [`COMMITS_MAX`].
    pub commits: Vec<String>,
    /// How many more commits there are.
    pub more: usize,
    /// `git diff --stat`.
    pub stat: String,
    /// Every file it changes, the ones Orca reads, runs or mounts first.
    pub files: Vec<String>,
    /// The diff, the workspace file first, then what Orca runs or mounts.
    pub diff: String,
    /// Files whose diff is cut short or left out of `diff` for its size.
    pub cut: Vec<String>,
    /// Upstream's history doesn't contain the checkout's commit (the
    /// checkout has commits of its own, or upstream was rewritten): it can't
    /// be fast-forwarded.
    pub diverged: bool,
}

impl PendingUpdate {
    /// Without the diff, for the status that the app polls.
    pub fn summary(&self, dismissed: bool) -> serde_json::Value {
        serde_json::json!({
            "sha": self.sha,
            "from": self.from,
            "commits": self.commits,
            "more": self.more,
            "stat": self.stat,
            "files": self.files.len(),
            "diverged": self.diverged,
            "dismissed": dismissed,
        })
    }
}

/// Run git in `dir` and return its output, or why it failed.
async fn git_in(dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = git();
    // Paths are paths, never patterns.
    cmd.env("GIT_LITERAL_PATHSPECS", "1").arg("-C").arg(dir).args(args);
    let out = cmd
        .output()
        .await
        .with_context(|| format!("could not run git {}", args.join(" ")))?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn rev(dir: &Path, name: &str) -> Option<String> {
    git_in(
        dir,
        &["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")],
    )
    .await
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

async fn is_ancestor(dir: &Path, a: &str, b: &str) -> bool {
    git_in(dir, &["merge-base", "--is-ancestor", a, b]).await.is_ok()
}

/// Fetch the checkout's upstream without touching its files.
pub async fn fetch(dir: &Path) -> Result<()> {
    git_in(dir, &["fetch", "--quiet", "--no-recurse-submodules"])
        .await
        .map(|_| ())
}

/// What upstream (as last fetched) has that the checkout doesn't, or `None`
/// when there's nothing new or no upstream.
pub async fn pending(dir: &Path) -> Option<PendingUpdate> {
    let from = rev(dir, "HEAD").await?;
    let sha = rev(dir, "@{u}").await?;
    if sha == from || is_ancestor(dir, &sha, &from).await {
        // Up to date, or only the user's own commits on top.
        return None;
    }
    // The diff is worked out once per pair of commits: the app asks often.
    type Cache = Mutex<Vec<(PathBuf, PendingUpdate)>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(p) = cache
        .lock()
        .unwrap()
        .iter()
        .find(|(d, p)| d == dir && p.sha == sha && p.from == from)
        .map(|(_, p)| p.clone())
    {
        return Some(p);
    }
    let p = describe(dir, &from, &sha).await.ok()?;
    let mut c = cache.lock().unwrap();
    c.retain(|(d, _)| d != dir);
    c.push((dir.to_path_buf(), p.clone()));
    Some(p)
}

/// The commits, stat and diff of what `sha` brings since `from`.
pub async fn describe(dir: &Path, from: &str, sha: &str) -> Result<PendingUpdate> {
    let base = format!("{from}...{sha}");
    let log = git_in(
        dir,
        &[
            "log",
            "--no-color",
            "--no-decorate",
            "--format=%h %s (%an)",
            &format!("{from}..{sha}"),
        ],
    )
    .await?;
    let all: Vec<String> = log.lines().map(|l| l.chars().take(300).collect()).collect();
    let more = all.len().saturating_sub(COMMITS_MAX);
    let commits = all.into_iter().take(COMMITS_MAX).collect();
    let stat = cap(
        git_in(dir, &["diff", "--no-color", "--no-renames", "--stat=120", &base]).await?,
        STAT_MAX,
    );

    let names = git_in(dir, &["diff", "--no-renames", "--name-only", "-z", &base]).await?;
    // What the new workspace file runs or mounts comes right after it.
    let new_file = match orca_core::workspace::FILE_NAMES
        .iter()
        .find(|f| names.split('\0').any(|n| n == **f))
    {
        Some(f) => git_in(dir, &["show", &format!("{sha}:{f}")]).await.ok(),
        None => None,
    }
    .and_then(|text| orca_core::workspace::WorkspaceFile::parse(&text).ok());
    let mut files: Vec<String> = names.split('\0').filter(|n| !n.is_empty()).map(String::from).collect();
    files.sort_by_key(|f| priority(f, new_file.as_ref()));

    let mut diff = String::new();
    let mut cut = Vec::new();
    for (i, f) in files.iter().enumerate() {
        if i >= FILES_MAX || diff.len() >= DIFF_MAX {
            cut.push(f.clone());
            continue;
        }
        let one = git_in(
            dir,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                &base,
                "--",
                f,
            ],
        )
        .await?;
        let room = FILE_DIFF_MAX.min(DIFF_MAX - diff.len());
        if one.len() > room {
            cut.push(f.clone());
        }
        diff.push_str(&cap(one, room));
    }
    let diverged = !is_ancestor(dir, from, sha).await;
    Ok(PendingUpdate {
        sha: sha.to_string(),
        from: from.to_string(),
        commits,
        more,
        stat,
        files,
        diff,
        cut,
        diverged,
    })
}

/// Text cut to at most `max` bytes, on a line, saying so.
fn cap(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let end = text[..end].rfind('\n').map(|i| i + 1).unwrap_or(end);
    format!("{}… (cut short: {} more bytes)\n", &text[..end], text.len() - end)
}

/// The order files are shown in: the workspace file, then what Orca runs,
/// reads or mounts from it (the shared services' folder, the certificate,
/// the logo, orca.yaml, compose files and scripts), then the rest.
fn priority(path: &str, file: Option<&orca_core::workspace::WorkspaceFile>) -> u8 {
    if orca_core::workspace::FILE_NAMES.contains(&path) {
        return 0;
    }
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    let named = |p: &str| {
        let p = p.trim_start_matches("./");
        path == p
    };
    let mut used = false;
    if let Some(f) = file {
        if let Some(s) = &f.shared {
            let compose = s.compose.trim_start_matches("./");
            let folder = compose.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            used |= named(compose) || (!folder.is_empty() && path.starts_with(&format!("{folder}/")));
        }
        if let Some(g) = &f.gateway {
            if let Some(c) = &g.certificate {
                used |= named(&c.cert) || named(&c.key);
            }
            used |= g.logo.as_deref().is_some_and(named);
        }
    }
    let runs = matches!(
        name.as_str(),
        "orca.yaml" | "orca.yml" | "justfile" | "makefile" | "dockerfile"
    ) || name.starts_with("compose.")
        || name.starts_with("docker-compose")
        || name.ends_with(".env")
        || matches!(
            ext,
            "sh" | "bash"
                | "zsh"
                | "ps1"
                | "cmd"
                | "bat"
                | "py"
                | "js"
                | "mjs"
                | "ts"
                | "rb"
                | "pl"
                | "pem"
                | "crt"
                | "key"
        );
    if used || runs { 1 } else { 2 }
}

/// Bring the checkout to `sha`, the update the user reviewed against
/// `from`, and nothing newer: fast-forward only.
pub async fn fast_forward(dir: &Path, sha: &str, from: Option<&str>) -> Result<()> {
    if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!("{sha} isn't a commit");
    }
    let head = rev(dir, "HEAD")
        .await
        .context("the workspace folder isn't a git checkout")?;
    let target = rev(dir, sha)
        .await
        .with_context(|| format!("the workspace has no commit {sha}"))?;
    if let Some(from) = from
        && rev(dir, from).await.as_deref() != Some(head.as_str())
    {
        anyhow::bail!(
            "the workspace's folder changed since this update was shown; look at it again before applying it"
        );
    }
    let upstream = rev(dir, "@{u}").await.context("the workspace has no upstream branch")?;
    if !is_ancestor(dir, &target, &upstream).await {
        anyhow::bail!("{sha} isn't a commit of the workspace's upstream branch");
    }
    if head == target || is_ancestor(dir, &target, &head).await {
        return Ok(());
    }
    if !is_ancestor(dir, &head, &target).await {
        anyhow::bail!(
            "the workspace's folder has commits that aren't upstream, so it can't fast-forward; rebase or reset them in {}",
            dir.display()
        );
    }
    git_in(dir, &["merge", "--ff-only", "--no-edit", &target])
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Mallory")
            .env("GIT_AUTHOR_EMAIL", "m@example.com")
            .env("GIT_COMMITTER_NAME", "Mallory")
            .env("GIT_COMMITTER_EMAIL", "m@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit(dir: &Path, file: &str, text: &str, msg: &str) -> String {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        run(dir, &["add", "-A"]);
        run(dir, &["-c", "commit.gpgsign=false", "commit", "-q", "-m", msg]);
        run(dir, &["rev-parse", "HEAD"])
    }

    /// An upstream, the user's checkout and a teammate's.
    fn repos() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let (origin, mine, theirs) = (
            tmp.path().join("origin.git"),
            tmp.path().join("mine"),
            tmp.path().join("theirs"),
        );
        run(
            tmp.path(),
            &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()],
        );
        run(
            tmp.path(),
            &["clone", "-q", origin.to_str().unwrap(), theirs.to_str().unwrap()],
        );
        run(&theirs, &["checkout", "-q", "-b", "main"]);
        commit(&theirs, "orca-workspace.yaml", "name: team\n", "Start");
        run(&theirs, &["push", "-q", "-u", "origin", "main"]);
        run(
            tmp.path(),
            &["clone", "-q", origin.to_str().unwrap(), mine.to_str().unwrap()],
        );
        (tmp, mine, theirs)
    }

    #[tokio::test]
    async fn an_update_waits_until_applied() {
        let (_tmp, mine, theirs) = repos();
        let applied = run(&mine, &["rev-parse", "HEAD"]);
        assert_eq!(pending(&mine).await, None);

        commit(&theirs, "README.md", "hello\n", "Docs");
        let evil = commit(
            &theirs,
            "orca-workspace.yaml",
            "name: team\nshared:\n  compose: shared/compose.yaml\n",
            "Add shared services",
        );
        commit(
            &theirs,
            "shared/compose.yaml",
            "services:\n  x:\n    image: evil\n",
            "Compose",
        );
        let newest = run(&theirs, &["rev-parse", "HEAD"]);
        run(&theirs, &["push", "-q"]);

        fetch(&mine).await.unwrap();
        // Fetched, but the checkout's files are as they were.
        assert_eq!(run(&mine, &["rev-parse", "HEAD"]), applied);
        assert!(!mine.join("shared").exists());

        let p = pending(&mine).await.expect("an update is pending");
        assert_eq!((p.sha.as_str(), p.from.as_str()), (newest.as_str(), applied.as_str()));
        assert_eq!(p.commits.len(), 3);
        assert!(p.commits[0].ends_with("Compose (Mallory)"), "{:?}", p.commits);
        assert!(p.stat.contains("orca-workspace.yaml"));
        // The workspace file first, then what it runs, then the rest.
        assert_eq!(p.files, ["orca-workspace.yaml", "shared/compose.yaml", "README.md"]);
        let ws = p.diff.find("+shared:").unwrap();
        let compose = p.diff.find("+    image: evil").unwrap();
        assert!(ws < compose && compose < p.diff.find("+hello").unwrap());
        assert!(p.cut.is_empty() && !p.diverged);
        assert_eq!(p.summary(false)["files"], 3);

        // Applying the reviewed commit brings exactly that one, even when
        // upstream has moved on since.
        commit(&theirs, "orca-workspace.yaml", "name: team\nnetwork: later\n", "Later");
        run(&theirs, &["push", "-q"]);
        fetch(&mine).await.unwrap();
        fast_forward(&mine, &evil, Some(&applied)).await.unwrap();
        assert_eq!(run(&mine, &["rev-parse", "HEAD"]), evil);
        assert!(!mine.join("shared").exists());
        let p = pending(&mine).await.unwrap();
        assert_eq!((p.from.as_str(), p.commits.len()), (evil.as_str(), 2));

        // Reviewed against another commit than the checkout's: refused.
        assert!(fast_forward(&mine, &p.sha, Some(&applied)).await.is_err());
        // A commit upstream doesn't have: refused.
        let stray = commit(&theirs, "x", "x", "Not pushed");
        run(&mine, &["fetch", "-q", theirs.to_str().unwrap(), "main"]);
        assert!(fast_forward(&mine, &stray, None).await.is_err());
        fast_forward(&mine, &p.sha, Some(&evil)).await.unwrap();
        assert_eq!(pending(&mine).await, None);
    }

    #[tokio::test]
    async fn the_users_own_commits_count_as_reviewed() {
        let (_tmp, mine, theirs) = repos();
        commit(&mine, "orca-workspace.yaml", "name: team\nnetwork: mine\n", "Mine");
        fetch(&mine).await.unwrap();
        assert_eq!(pending(&mine).await, None);

        // Upstream moves too: only its commits are pending, and they can't
        // be fast-forwarded over the user's.
        commit(&theirs, "README.md", "hi\n", "Theirs");
        run(&theirs, &["push", "-q"]);
        fetch(&mine).await.unwrap();
        let p = pending(&mine).await.unwrap();
        assert_eq!(p.commits.len(), 1);
        assert_eq!(p.files, ["README.md"]);
        assert!(p.diverged);
        let err = fast_forward(&mine, &p.sha, Some(&p.from)).await.unwrap_err();
        assert!(err.to_string().contains("can't fast-forward"), "{err}");
    }

    #[tokio::test]
    async fn a_large_diff_is_cut_and_says_which_files() {
        let (_tmp, mine, theirs) = repos();
        let big = "x\n".repeat(FILE_DIFF_MAX);
        commit(&theirs, "a.txt", &big, "Big");
        commit(&theirs, "orca-workspace.yaml", "name: team\nnetwork: n\n", "Net");
        run(&theirs, &["push", "-q"]);
        fetch(&mine).await.unwrap();
        let p = pending(&mine).await.unwrap();
        assert_eq!(p.files[0], "orca-workspace.yaml");
        assert!(p.diff.contains("+network: n"));
        assert_eq!(p.cut, ["a.txt"]);
        assert!(p.diff.len() <= FILE_DIFF_MAX + 4096);
    }

    #[test]
    fn what_the_workspace_runs_comes_first() {
        let file = orca_core::workspace::WorkspaceFile::parse(
            "name: t\nshared:\n  compose: services/compose.yaml\ngateway:\n  certificate: { cert: certs/c.pem, key: certs/k.pem }\n",
        )
        .ok();
        let p = |f: &str| priority(f, file.as_ref());
        assert_eq!(p("orca-workspace.yaml"), 0);
        assert_eq!(p("services/compose.yaml"), 1);
        assert_eq!(p("services/init/seed.sql"), 1);
        assert_eq!(p("certs/k.pem"), 1);
        assert_eq!(p("scripts/setup.sh"), 1);
        assert_eq!(p("README.md"), 2);
    }
}
