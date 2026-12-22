//! Process spawning helpers shared across feature gates.

use std::path::Path;
use std::process::Command;

/// Repository-local Git environment variables exported by hooks (such as
/// `pre-push` or `pre-commit` in linked worktrees, where `GIT_DIR` is set
/// without `GIT_WORK_TREE`) and `-c` config overrides.
///
/// `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_NOSYSTEM`, and `GIT_CONFIG_SYSTEM` are
/// intentionally preserved so outer test harnesses can isolate subprocesses
/// from operator-level `~/.gitconfig`.
const GIT_LOCAL_ENV_VARS: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_QUARANTINE_PATH",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_SUPER_PREFIX",
    "GIT_WORK_TREE",
];

/// Git session env vars (set by hooks like pre-push) must never leak into
/// repo-scoped queries or fixture `git init` calls: `git -C <path>` or
/// `git init` with `GIT_DIR` present operates on the *calling* repo,
/// misattributing queries or flipping `core.bare = true` in `.git/config`.
pub fn git_command_isolated() -> Command {
    let mut cmd = Command::new("git");
    clear_git_local_env(&mut cmd);
    cmd
}

fn clear_git_local_env(cmd: &mut Command) {
    for var in GIT_LOCAL_ENV_VARS {
        cmd.env_remove(var);
    }
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("GIT_CONFIG_KEY_") || name.starts_with("GIT_CONFIG_VALUE_") {
            cmd.env_remove(&key);
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    const CHILD_MARKER: &str = "AICX_GIT_ENV_ISOLATION_CHILD";
    const CHILD_FIXTURE_ENV: &str = "AICX_GIT_ENV_ISOLATION_FIXTURE_DIR";
    const CHILD_RECEIPT_ENV: &str = "AICX_GIT_ENV_ISOLATION_RECEIPT";

    #[test]
    fn git_command_isolated_ignores_inherited_git_dir_during_tempdir_init() {
        if std::env::var_os(CHILD_MARKER).is_some() {
            assert!(
                std::env::var_os("GIT_DIR").is_some(),
                "child must inherit poisoned GIT_DIR"
            );
            assert!(
                std::env::var_os("GIT_WORK_TREE").is_none(),
                "child must not inherit GIT_WORK_TREE"
            );
            assert_eq!(
                std::env::var("GIT_CONFIG_KEY_0").as_deref(),
                Ok("aicx.poisoned"),
                "child must inherit dynamic GIT_CONFIG_KEY_0"
            );

            let fixture_dir = PathBuf::from(
                std::env::var_os(CHILD_FIXTURE_ENV).expect("fixture dir path in child"),
            );
            let receipt =
                PathBuf::from(std::env::var_os(CHILD_RECEIPT_ENV).expect("receipt path in child"));
            fs::create_dir_all(&fixture_dir).expect("create child fixture dir");

            let init_status = git_command_isolated()
                .current_dir(&fixture_dir)
                .args(["init", "-q"])
                .status()
                .expect("run isolated git init in child");
            assert!(init_status.success(), "isolated git init failed");

            let poisoned_probe = git_command_isolated()
                .arg("-C")
                .arg(&fixture_dir)
                .args(["config", "--get", "aicx.poisoned"])
                .output()
                .expect("probe GIT_CONFIG_KEY_0 leak");
            assert!(
                !poisoned_probe.status.success(),
                "dynamic GIT_CONFIG_KEY_0 leaked into isolated git command"
            );

            let global_probe = git_command_isolated()
                .arg("-C")
                .arg(&fixture_dir)
                .args(["config", "--get", "user.email"])
                .output()
                .expect("probe preserved GIT_CONFIG_GLOBAL");
            assert!(
                global_probe.status.success(),
                "GIT_CONFIG_GLOBAL isolation should remain intact"
            );
            assert_eq!(
                String::from_utf8_lossy(&global_probe.stdout).trim(),
                "isolated-harness@example.invalid"
            );

            fs::write(&receipt, b"ok").expect("write child receipt");
            return;
        }

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after unix epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "aicx-git-env-isolation-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create test root");

        let parent_repo = root.join("parent");
        let linked_wt = root.join("linked");
        let fixture_dir = root.join("fixture");
        let global_cfg = root.join("gitconfig-global");
        let receipt = root.join("child.receipt");

        fs::write(
            &global_cfg,
            "[user]\n\tname = Isolated Harness\n\temail = isolated-harness@example.invalid\n",
        )
        .expect("write isolated global gitconfig");

        let run_setup = |args: &[&str], repo: &Path| {
            let status = git_command_isolated()
                .arg("-C")
                .arg(repo)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", &global_cfg)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .expect("run setup git command");
            assert!(status.success(), "setup git command failed: {args:?}");
        };

        fs::create_dir_all(&parent_repo).expect("create parent repo");
        run_setup(&["init", "-q"], &parent_repo);
        run_setup(&["config", "core.bare", "false"], &parent_repo);
        fs::write(parent_repo.join("README.md"), "seed\n").expect("write seed file");
        run_setup(&["add", "README.md"], &parent_repo);
        run_setup(&["commit", "-q", "--no-verify", "-m", "seed"], &parent_repo);

        let wt_arg = linked_wt.to_str().expect("utf-8 temp path");
        run_setup(
            &["worktree", "add", "-q", "-b", "wt-test", wt_arg],
            &parent_repo,
        );

        let git_dir_out = git_command_isolated()
            .arg("-C")
            .arg(&linked_wt)
            .args(["rev-parse", "--path-format=absolute", "--git-dir"])
            .output()
            .expect("resolve linked worktree git-dir");
        assert!(git_dir_out.status.success(), "resolve git-dir failed");
        let wt_git_dir = PathBuf::from(String::from_utf8_lossy(&git_dir_out.stdout).trim());

        let child_status = Command::new(
            std::env::current_exe().expect("resolve current test binary"),
        )
        .arg("git_env::tests::git_command_isolated_ignores_inherited_git_dir_during_tempdir_init")
        .arg("--exact")
        .arg("--nocapture")
        .env(CHILD_MARKER, "1")
        .env(CHILD_FIXTURE_ENV, &fixture_dir)
        .env(CHILD_RECEIPT_ENV, &receipt)
        .env("GIT_DIR", &wt_git_dir)
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "aicx.poisoned")
        .env("GIT_CONFIG_VALUE_0", "1")
        .env("GIT_CONFIG_GLOBAL", &global_cfg)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status();

        let completed = receipt.is_file();
        let fixture_initialized = fixture_dir.join(".git").is_dir();
        let bare_out = git_command_isolated()
            .arg("-C")
            .arg(&parent_repo)
            .args(["config", "--bool", "--get", "core.bare"])
            .output()
            .expect("query parent core.bare");
        let bare_val = String::from_utf8_lossy(&bare_out.stdout).trim().to_string();

        let _ = fs::remove_dir_all(&root);

        let child_status = child_status.expect("spawn child test binary");
        assert!(child_status.success(), "child exited with {child_status}");
        assert!(completed, "child did not write completion receipt");
        assert!(fixture_initialized, "fixture/.git was not created");
        assert_eq!(bare_val, "false", "parent core.bare was mutated");
    }
}
