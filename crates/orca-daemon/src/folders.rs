//! Opening a project folder: what's in it before Orca starts it, and a
//! first compose file for a folder that has none. Never overwrites a file.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::response::IntoResponse;
use orca_core::compose;
use orca_core::dev::override_gen::model_profiles;
use orca_core::runtime::ContainerRuntime;
use serde::Deserialize;

use crate::api::{ApiError, COMPOSE_FILE_NAMES};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct PathBody {
    path: String,
}

/// An absolute folder that exists, with symlinks resolved.
fn folder(p: &str) -> Result<PathBuf, ApiError> {
    let path = Path::new(p.trim());
    if !path.is_absolute() {
        return Err(ApiError::bad_request(format!("'{p}' is not an absolute path")));
    }
    let path = path
        .canonicalize()
        .map_err(|e| ApiError::bad_request(format!("'{p}' can't be read: {e}")))?;
    // A file (a compose file or anything else dropped on the window) stands for its folder.
    let path = if path.is_file() {
        path.parent().map(Path::to_path_buf).unwrap_or(path)
    } else {
        path
    };
    if !path.is_dir() {
        return Err(ApiError::bad_request(format!("'{p}' is not a folder")));
    }
    Ok(path)
}

/// The compose project name Compose gives a folder: lowercased, only
/// letters, digits, `-` and `_`, not starting with `-` or `_`.
pub fn project_name(dir: &Path) -> anyhow::Result<String> {
    let name: String = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let name = name.trim_start_matches(['-', '_']).to_string();
    if name.is_empty() {
        anyhow::bail!(
            "Compose can't name a project after the folder '{}'. Rename it to start with a letter or digit.",
            dir.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        );
    }
    Ok(name)
}

/// The name a folder's stack runs under: its compose file's `name:` (which
/// may come from `.env`, as in `name: ${NAME:-shop}`), else the folder's.
pub async fn stack_name(state: &AppState, dir: &Path) -> anyhow::Result<String> {
    match crate::api::compose_project_name(state, dir).await {
        Some(name) => Ok(name),
        None => project_name(dir),
    }
}

/// `POST /folders/inspect`: what Orca would start from a folder.
pub async fn inspect(
    State(state): State<Arc<AppState>>,
    Json(body): Json<PathBody>,
) -> Result<impl IntoResponse, ApiError> {
    let dir = folder(&body.path)?;
    let dir_str = dir.to_string_lossy().to_string();
    let name = stack_name(&state, &dir)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let orca_yaml = ["orca.yaml", "orca.yml"].iter().any(|f| dir.join(f).is_file());
    let git = dir.join(".git").exists();

    // orca.yaml's `compose:` list, else the files Compose finds by itself.
    let mut error = None;
    let listed = crate::api::orca_yaml_compose_files(&dir).unwrap_or_else(|e| {
        error = Some(e.to_string());
        None
    });
    let config = listed.as_ref().map(|l| l.join(","));
    let compose_files: Vec<String> = match &listed {
        Some(files) => files
            .iter()
            .map(|f| {
                Path::new(f)
                    .strip_prefix(&dir)
                    .map(|r| r.to_string_lossy().to_string())
                    .unwrap_or_else(|_| f.clone())
            })
            .collect(),
        None => COMPOSE_FILE_NAMES
            .iter()
            .filter(|f| dir.join(f).is_file())
            .map(|f| f.to_string())
            .collect(),
    };

    // A stack with this name: from this folder (already running), or from
    // another folder with the same name, which starting this one would replace.
    let (mut stack, mut conflict) = (None, None);
    if let Ok(containers) = state.rt().await.list_containers(true).await {
        for s in compose::extract_projects(&containers) {
            let from = s.working_dir.as_deref().and_then(|w| Path::new(w).canonicalize().ok());
            if from.as_deref() == Some(dir.as_path()) {
                stack = Some(s.name);
            } else if s.name == name {
                conflict = s.working_dir.clone();
            }
        }
    }

    let (mut services, mut profiles, mut missing) = (Vec::new(), Vec::new(), Vec::new());
    if !compose_files.is_empty() && error.is_none() {
        match crate::stack_profiles::load_model(&state, &name, &dir_str, config.as_deref()).await {
            Ok(model) => {
                services = model.services.keys().cloned().collect();
                profiles = model_profiles(&model);
            }
            Err(e) => {
                // Variables the file requires (`${NPMRC:?…}`) that have no
                // value: asked for in the dialog, not an error. The services
                // are read again without filling variables in.
                missing = missing_variables(&e.to_string());
                if missing.is_empty() {
                    error = Some(e.to_string());
                } else if let Ok((s, p)) = raw_services(&state, &name, &dir_str, config.as_deref()).await {
                    (services, profiles) = (s, p);
                }
            }
        }
    }

    Ok(Json(serde_json::json!({
        "path": dir_str,
        // For people: `~/code/shop` rather than the full home path.
        "display_path": dirs::home_dir()
            .and_then(|h| dir.strip_prefix(&h).ok().map(|r| format!("~/{}", r.display())))
            .unwrap_or_else(|| dir_str.clone()),
        "name": name,
        "compose_files": compose_files,
        "orca_yaml": orca_yaml,
        "git": git,
        "services": services,
        "profiles": profiles,
        "stack": stack,
        "conflict": conflict,
        "missing_variables": missing,
        "error": error,
    })))
}

/// The services and profiles of a file whose required variables aren't set
/// yet: read without filling variables in, so only names are reliable.
async fn raw_services(
    state: &AppState,
    name: &str,
    dir: &str,
    config: Option<&str>,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let args: Vec<String> = [
        "-p",
        name,
        "--profile",
        "*",
        "config",
        "--no-interpolate",
        "--format",
        "json",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let out = state.rt().await.compose_args(dir, config, &args).await?;
    if !out.success {
        anyhow::bail!("{}", out.stderr.trim());
    }
    let model: serde_json::Value = serde_json::from_str(&out.stdout)?;
    let services = model["services"].as_object().cloned().unwrap_or_default();
    let mut profiles: Vec<String> = services
        .values()
        .filter_map(|s| s["profiles"].as_array())
        .flatten()
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect();
    profiles.sort();
    profiles.dedup();
    Ok((services.keys().cloned().collect(), profiles))
}

/// Compose's "required variable NPMRC is missing a value: NPMRC must be set"
/// as `[{name, hint}]`, once per variable, in the order Compose names them.
fn missing_variables(compose_error: &str) -> Vec<serde_json::Value> {
    const MARK: &str = "required variable ";
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for line in compose_error.lines() {
        let Some(at) = line.find(MARK) else { continue };
        let rest = &line[at + MARK.len()..];
        let Some((name, after)) = rest.split_once(" is missing a value") else {
            continue;
        };
        if !valid_env_name(name) || !seen.insert(name.to_string()) {
            continue;
        }
        let hint = after.strip_prefix(':').map(str::trim).unwrap_or_default();
        out.push(serde_json::json!({ "name": name, "hint": hint }));
    }
    out
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Deserialize)]
pub struct EnvBody {
    path: String,
    values: std::collections::BTreeMap<String, String>,
}

/// `POST /folders/env`: set variables in the folder's `.env`, which Compose
/// reads by itself. A variable already there gets the new value in its line;
/// everything else in the file stays as it was.
pub async fn set_env(Json(body): Json<EnvBody>) -> Result<impl IntoResponse, ApiError> {
    let dir = folder(&body.path)?;
    let file = dir.join(".env");
    let existing = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(ApiError::bad_request(format!("Can't read {}: {e}", file.display()))),
    };
    let text = with_env_values(&existing, &body.values).map_err(ApiError::bad_request)?;
    write_env_file(&file, &text)
        .map_err(|e| ApiError::bad_request(format!("Can't write {}: {e:#}", file.display())))?;
    Ok(Json(serde_json::json!({ "path": file.to_string_lossy() })))
}

/// Write a folder's `.env`, which holds the values its compose file
/// requires (passwords, tokens), readable by its owner only (mode 600):
/// to a temporary file first, then renamed over it. A symlinked `.env`
/// keeps its link; the file it points to is replaced.
fn write_env_file(file: &Path, text: &str) -> anyhow::Result<()> {
    let file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
    let tmp = file.with_extension("orca-tmp");
    crate::workspace::write_private(&tmp, text)?;
    if let Err(e) = std::fs::rename(&tmp, &file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// `existing` (a .env file) with `values` set: replaced where the variable
/// has a line, added at the end where it hasn't.
fn with_env_values(existing: &str, values: &std::collections::BTreeMap<String, String>) -> Result<String, String> {
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    for (name, value) in values {
        if !valid_env_name(name) {
            return Err(format!("'{name}' isn't a variable name"));
        }
        if value.contains(['\n', '\r']) {
            return Err(format!("{name}'s value has a line break"));
        }
        // Single quotes keep the value as typed: no $ expansion, no escapes.
        let line = if value.contains('\'')
            || value.is_empty()
            || value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/._-~:@+,".contains(c))
        {
            format!("{name}={value}")
        } else {
            format!("{name}='{value}'")
        };
        let defines = |l: &String| {
            let l = l.trim_start();
            let l = l.strip_prefix("export ").unwrap_or(l).trim_start();
            l.strip_prefix(name.as_str())
                .is_some_and(|r| r.trim_start().starts_with('='))
        };
        match lines.iter().position(defines) {
            Some(i) => lines[i] = line,
            None => lines.push(line),
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    Ok(text)
}

#[derive(Deserialize)]
pub struct CreateBody {
    path: String,
    content: String,
}

/// `POST /folders/compose`: write a first `compose.yaml` into a folder that
/// has no compose file. Checked with `compose config` first; nothing is left
/// behind when it's invalid.
pub async fn create_compose(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateBody>,
) -> Result<impl IntoResponse, ApiError> {
    let dir = folder(&body.path)?;
    if let Some(existing) = COMPOSE_FILE_NAMES.iter().find(|f| dir.join(f).is_file()) {
        return Err(ApiError::bad_request(format!(
            "This folder already has {existing}. Orca won't overwrite it; open the folder to start it."
        )));
    }
    if body.content.trim().is_empty() || body.content.len() > 1024 * 1024 {
        return Err(ApiError::bad_request("The compose file is empty or too large"));
    }
    let file = dir.join("compose.yaml");
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
            .map_err(|e| ApiError::bad_request(format!("Can't create {}: {e}", file.display())))?;
        f.write_all(body.content.as_bytes())
            .map_err(|e| ApiError::bad_request(format!("Can't write {}: {e}", file.display())))?;
    }
    // Check the file's own structure only: variables from an .env that
    // doesn't exist yet, or another file next to it, aren't its problem.
    let dir_str = dir.to_string_lossy().to_string();
    let file_str = file.to_string_lossy().to_string();
    let args = ["config", "-q", "--no-interpolate"].map(String::from);
    match state.rt().await.compose_args(&dir_str, Some(&file_str), &args).await {
        Ok(out) if !out.success => {
            let _ = std::fs::remove_file(&file);
            Err(ApiError::bad_request(format!("Not saved: {}", out.stderr.trim())))
        }
        // Valid, or Compose couldn't run to check it: keep the file.
        _ => Ok(Json(serde_json::json!({ "path": file_str }))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn env_file_is_written_for_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("orca-folder-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(".env");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        write_env_file(&file, "A=1\n").unwrap();
        assert_eq!(mode(&file), 0o600);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A=1\n");

        // One that was readable by others is narrowed, and so is a
        // left-over temporary file.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let tmp = dir.join(".env.orca-tmp");
        std::fs::write(&tmp, "old").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_env_file(&file, "A=2\n").unwrap();
        assert_eq!(mode(&file), 0o600);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A=2\n");
        assert!(!tmp.exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_missing_variables() {
        let err = "compose could not read the stack: error while interpolating services.a.volumes.[]: required variable NPMRC is missing a value: NPMRC must be set - run via `just`, or export it\n\
                   error while interpolating services.b.volumes.[]: required variable NPMRC is missing a value: NPMRC must be set - run via `just`, or export it\n\
                   error while interpolating services.c.environment.KEY: required variable API_KEY is missing a value";
        let vars = missing_variables(err);
        assert_eq!(vars.len(), 2);
        assert_eq!(vars[0]["name"], "NPMRC");
        assert_eq!(vars[0]["hint"], "NPMRC must be set - run via `just`, or export it");
        assert_eq!(vars[1]["name"], "API_KEY");
        assert_eq!(vars[1]["hint"], "");
        assert!(missing_variables("yaml: line 3: did not find expected key").is_empty());
    }

    #[test]
    fn sets_env_values() {
        let mut v = std::collections::BTreeMap::new();
        v.insert("NPMRC".to_string(), "/Users/me/.npmrc".to_string());
        v.insert("TOKEN".to_string(), "a b$c".to_string());
        let out = with_env_values("# comment\nNPMRC=\nOTHER=1\n", &v).unwrap();
        assert_eq!(out, "# comment\nNPMRC=/Users/me/.npmrc\nOTHER=1\nTOKEN='a b$c'\n");
        assert_eq!(
            with_env_values("", &v).unwrap(),
            "NPMRC=/Users/me/.npmrc\nTOKEN='a b$c'\n"
        );
        let mut bad = std::collections::BTreeMap::new();
        bad.insert("X".to_string(), "a\nb".to_string());
        assert!(with_env_values("", &bad).is_err());
        bad.clear();
        bad.insert("1X".to_string(), "a".to_string());
        assert!(with_env_values("", &bad).is_err());
    }

    #[test]
    fn names_like_compose() {
        assert_eq!(project_name(Path::new("/x/My Shop.v2")).unwrap(), "myshopv2");
        assert_eq!(project_name(Path::new("/x/shop-api_1")).unwrap(), "shop-api_1");
        assert_eq!(project_name(Path::new("/x/_shop")).unwrap(), "shop");
        assert!(project_name(Path::new("/x/日本")).is_err());
    }
}
