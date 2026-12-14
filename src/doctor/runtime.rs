//! Repair the macOS AICX runtime ownership contract from one doctor command.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Serialize;

const REPAIR_MCP_SCRIPT: &str = include_str!("../../tools/repair-mcp-runtime.sh");
const INSTALL_REINDEX_SCRIPT: &str = include_str!("../../tools/install-reindex-schedule.sh");
const PLIST_SECRET_HELPER: &str = include_str!("../../tools/plist_secret_migrate.py");
const REINDEX_INTERVAL_SECONDS: &str = "8640";

/// Deletes the materialized helper when the embedded `bash -s` child has exited.
struct PlistSecretHelper(PathBuf);

impl Drop for PlistSecretHelper {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn materialize_plist_secret_helper() -> Result<PlistSecretHelper> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock must follow the Unix epoch")?
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "aicx-plist-secret-migrate-{}-{nanos}.py",
        std::process::id()
    ));
    std::fs::write(&path, PLIST_SECRET_HELPER)
        .with_context(|| format!("write secret migration helper {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&path);
            return Err(error)
                .with_context(|| format!("restrict secret migration helper {}", path.display()));
        }
    }
    Ok(PlistSecretHelper(path))
}

#[derive(Debug, Serialize)]
pub struct RuntimeRepairReport {
    pub status: &'static str,
    pub launcher: PathBuf,
    pub mcp_service: String,
    pub index_scheduler: String,
    pub reindex_interval_seconds: u64,
}

fn public_launcher() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("AICX_RUNTIME_BIN").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        bail!("AICX_RUNTIME_BIN is not a file: {}", path.display());
    }
    std::env::current_exe()
        .context("resolve the running `aicx` executable")
        .or_else(|_| which::which("aicx").context("resolve the public `aicx` launcher on PATH"))
}

fn run_script(script: &str, launcher: &Path, extra_env: Option<(&str, &str)>) -> Result<String> {
    // `bash -s` has no sibling directory, so the secret helper has to travel
    // beside the embedded script or a plist key would be deleted with nowhere
    // to go.
    let helper = materialize_plist_secret_helper()?;
    let mut command = Command::new("/bin/bash");
    command
        .arg("-s")
        .env("AICX_BIN", launcher)
        .env("AICX_PLIST_SECRET_HELPER", &helper.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some((key, value)) = extra_env {
        command.env(key, value);
    }
    let mut child = command.spawn().context("start embedded runtime repair")?;
    child
        .stdin
        .take()
        .context("open runtime repair stdin")?
        .write_all(script.as_bytes())
        .context("send embedded runtime repair")?;
    let output = child
        .wait_with_output()
        .context("wait for embedded runtime repair")?;
    drop(helper);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = match (stdout.is_empty(), stderr.is_empty()) {
            (false, false) => format!("{stdout}\n{stderr}"),
            (false, true) => stdout,
            _ => stderr,
        };
        bail!("runtime repair failed: {detail}");
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn repair_runtime() -> Result<RuntimeRepairReport> {
    if !cfg!(target_os = "macos") {
        bail!("runtime repair currently supports macOS launchd installations only");
    }
    let launcher = public_launcher()?;
    let mcp_service = run_script(REPAIR_MCP_SCRIPT, &launcher, None)?;
    let index_scheduler = run_script(
        INSTALL_REINDEX_SCRIPT,
        &launcher,
        Some(("AICX_REINDEX_INTERVAL", REINDEX_INTERVAL_SECONDS)),
    )
    .context(
        "MCP is a healthy reader-only service; index scheduler repair failed and attempted \
         to restore its previous state. Inspect the scheduler error before retrying",
    )?;
    Ok(RuntimeRepairReport {
        status: "repaired",
        launcher,
        mcp_service,
        index_scheduler,
        reindex_interval_seconds: 8_640,
    })
}

pub fn format_runtime_repair_text(report: &RuntimeRepairReport) -> String {
    format!(
        "aicx runtime repaired\n\n{}\n{}\n\n  ownership: MCP serves requests (Bearer auth always on); `aicx maintain --scheduled` runs hot refresh/index every 2h24m\n  secrets: keep API keys in <AICX_HOME>/secrets.env (0600); service units carry none\n",
        report.mcp_service, report.index_scheduler
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn embedded_runtime_repair_passes_mocked_regressions() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock must follow the Unix epoch")
            .as_nanos();
        let script_path = std::env::temp_dir().join(format!(
            "aicx-embedded-runtime-repair-{}-{nonce}.sh",
            std::process::id()
        ));
        fs::write(&script_path, REPAIR_MCP_SCRIPT)
            .expect("materialize the embedded runtime repair for its mocked regression suite");
        let output = Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tools/repair_mcp_runtime_selftest.py"
            ))
            .arg(&script_path)
            .output()
            .expect("run the embedded runtime repair regression suite");
        let _ = fs::remove_file(&script_path);
        assert!(
            output.status.success(),
            "embedded runtime repair regression suite failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn repair_uses_short_lived_indexer_every_8640_seconds() {
        assert_eq!(REINDEX_INTERVAL_SECONDS, "8640");
        assert!(INSTALL_REINDEX_SCRIPT.contains("<string>maintain</string>"));
        assert!(INSTALL_REINDEX_SCRIPT.contains("<string>--scheduled</string>"));
        assert!(!INSTALL_REINDEX_SCRIPT.contains("scheduled-refresh.py"));
        assert!(REPAIR_MCP_SCRIPT.contains("AICX_PLIST_SECRET_HELPER"));
        assert!(INSTALL_REINDEX_SCRIPT.contains("AICX_PLIST_SECRET_HELPER"));
        assert!(PLIST_SECRET_HELPER.contains("MAX_ENV_FILE_BYTES"));
        assert!(PLIST_SECRET_HELPER.contains("128 * 1024"));
    }
}
