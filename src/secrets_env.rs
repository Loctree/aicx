//! `<AICX_HOME>/secrets.env` loader shared by the `aicx` and `aicx-mcp` binaries.
//!
//! Service units (launchd plists, systemd units) must never carry secret
//! values. Instead a `0600` file next to the rest of the AICX home holds
//! `KEY=VALUE` lines, and both binaries read it once at startup.
//!
//! Each binary includes this file as a private module (`aicx` through
//! `mod secrets_env;`, `aicx-mcp` through `#[path]`) because the library crate
//! has no business mutating its host process environment.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use std::path::Path;

const SECRETS_FILENAME: &str = "secrets.env";

/// Load `<AICX_HOME>/secrets.env` into the process environment.
///
/// Contract:
/// - absent file: silent no-op;
/// - Unix: a file readable by group or others (`mode & 0o077 != 0`) is refused
///   with one warning naming the path and `chmod 600`;
/// - lines are `KEY=VALUE` (optional `export ` prefix, optional matching single
///   or double quotes); blanks and `#` comments are ignored;
/// - only variables that are not already set in the process are applied, so an
///   explicit environment always wins over the file;
/// - values are never printed.
///
/// Must be the first call in `main()`, before any thread (tokio runtime,
/// tracing workers) exists: mutating the environment is only sound while the
/// process is single-threaded.
pub fn load_secrets_env() {
    let Ok(home) = aicx::aicx_home::resolve() else {
        return;
    };
    load_secrets_env_from(&home.join(SECRETS_FILENAME));
}

fn load_secrets_env_from(path: &Path) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if !metadata.is_file() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            eprintln!(
                "aicx: ignoring {} because group/other can read it; run `chmod 600 {}`",
                path.display(),
                path.display()
            );
            return;
        }
    }
    let raw = match aicx::sanitize::read_to_string_validated(path) {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("aicx: cannot read {}: {error}", path.display());
            return;
        }
    };
    for (key, value) in parse_secrets_env(&raw) {
        if std::env::var_os(&key).is_some() {
            continue;
        }
        // SAFETY: `load_secrets_env` is the first call in `main()`, before any
        // thread exists, so no other thread can read or write the environment
        // concurrently. `parse_secrets_env` guarantees a non-empty key made of
        // `[A-Za-z0-9_]` and a value without NUL, the only inputs `set_var`
        // rejects by panicking.
        unsafe { std::env::set_var(&key, &value) };
    }
}

fn parse_secrets_env(raw: &str) -> Vec<(String, String)> {
    raw.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let line = line.strip_prefix("export ").map_or(line, str::trim_start);
            let (key, value) = line.split_once('=')?;
            let key = key.trim();
            if !is_env_name(key) {
                return None;
            }
            let value = unquote(value.trim());
            if value.contains('\0') {
                return None;
            }
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn unquote(value: &str) -> &str {
    for quote in ['"', '\''] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return &value[1..value.len() - 1];
        }
    }
    value
}
