//! Process spawning helpers shared across feature gates.

use std::path::Path;
use std::process::Command;

/// Git session env vars (set by hooks like pre-push) must never leak into
/// repo-scoped queries: `git -C <path>` with `GIT_DIR` present operates on
/// the *calling* repo, misattributing or failing outright.
pub fn git_command_isolated() -> Command {
    let mut cmd = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_QUARANTINE_PATH",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

/// Case-fold and normalize separators so catalog admission and project
/// disambiguation share one canonical `<owner>/<repo>` representation.
/// Hyphens inside a segment stay; only path separators are folded.
pub(crate) fn canonicalize_project_slug(raw: &str) -> String {
    raw.replace('\\', "/")
        .split('/')
        .filter(|segment| !segment.trim().is_empty())
        .map(|segment| segment.trim().to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("/")
}

/// Parse a git remote URL (HTTPS, SSH, SCP-style, or path-like) into a
/// canonical lowercase `<owner>/<repo>` slug.
pub fn project_slug_from_remote(remote: &str) -> Option<String> {
    let trimmed = remote
        .trim()
        .split(['?', '#'])
        .next()?
        .trim_end_matches('/')
        .trim_end_matches(".git");
    let path = if let Some((_, rest)) = trimmed.split_once("://") {
        rest.split_once('/')?.1
    } else if let Some((_, rest)) = trimmed.rsplit_once(':') {
        rest
    } else {
        trimmed
    };
    let mut parts = path.split('/').filter(|part| !part.is_empty()).rev();
    let repository = parts.next()?.trim();
    let organization = parts.next()?.trim();
    if organization.is_empty() || repository.is_empty() {
        return None;
    }
    Some(canonicalize_project_slug(&format!(
        "{organization}/{repository}"
    )))
}

/// Resolve the canonical `<owner>/<repo>` slug from `dir`'s git `origin`
/// remote, if `dir` is inside a git checkout with a parseable `origin`.
pub(crate) fn checkout_remote_project(dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    let output = git_command_isolated()
        .arg("-C")
        .arg(dir)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    project_slug_from_remote(String::from_utf8_lossy(&output.stdout).trim())
}
