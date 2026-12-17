//! Accepted `<AICX_HOME>/secrets.env` reader.
//!
//! The binaries load assignments into the process environment. Doctor only
//! asks whether a named key is present. Neither path prints a value.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_SECRETS_ENV_BYTES: u64 = 128 * 1024;

static LOADED_ENV_NAMES: OnceLock<Mutex<HashMap<PathBuf, HashSet<String>>>> = OnceLock::new();

fn normalize_env_file_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Record that `env_name` was populated into the process environment from
/// `path` during startup loading (names only, never values).
pub fn record_loaded_env_name(path: &Path, env_name: &str) {
    let canonical = normalize_env_file_path(path);
    let registry = LOADED_ENV_NAMES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .entry(canonical)
        .or_default()
        .insert(env_name.to_string());
}

fn was_loaded_from_env_file(path: &Path, env_name: &str) -> bool {
    let Some(registry) = LOADED_ENV_NAMES.get() else {
        return false;
    };
    let canonical = normalize_env_file_path(path);
    let guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .get(&canonical)
        .is_some_and(|names| names.contains(env_name))
}

/// Where a configured env-var name resolves. The enum never carries a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvVarSource {
    /// Non-empty value already in the process environment.
    ProcessEnv,
    /// Absent from the process environment and present in an accepted env file.
    SecretsFile,
    /// Not usable. `ignored` is a static reason when the env file was refused.
    Missing { ignored: Option<&'static str> },
    /// The process environment has the name set to an empty value.
    /// The file cannot override it, matching the startup loader.
    EmptyInProcess,
}

enum EnvFileBody {
    Absent,
    Rejected(&'static str),
    Accepted(Vec<(String, String)>),
}

enum ReadEnvFile {
    Absent,
    Rejected(&'static str),
    Text(String),
}

/// Hand each accepted `KEY=VALUE` pair to `apply`.
///
/// Absent file: silent. Refused file: one warning that names the path and
/// `chmod 600` when the mode is wrong, and never a value. The library does
/// not call `set_var`; the binary loader does, and only while it is still
/// single-threaded.
pub fn for_each_accepted_entry(path: &Path, mut apply: impl FnMut(&str, &str)) {
    if let EnvFileBody::Accepted(entries) = load_env_file_body(path, true) {
        for (key, value) in entries {
            apply(&key, &value);
        }
    }
}

/// Resolve `env_name` from the process environment or `<home>/secrets.env`.
///
/// A non-empty process value wins, matching the loader. A secrets file that
/// is a symlink or not mode `0600` does not count. The returned status has
/// no value in it.
pub fn env_var_source(home: &Path, env_name: &str) -> EnvVarSource {
    let path = crate::aicx_home::secrets_env_path(home);
    match std::env::var(env_name) {
        Ok(value) if !value.trim().is_empty() => {
            if was_loaded_from_env_file(&path, env_name) {
                return EnvVarSource::SecretsFile;
            }
            return EnvVarSource::ProcessEnv;
        }
        Ok(_) => return EnvVarSource::EmptyInProcess,
        Err(_) => {}
    }
    match load_env_file_body(&path, false) {
        EnvFileBody::Accepted(entries)
            if entries
                .iter()
                .any(|(key, value)| key == env_name && !value.trim().is_empty()) =>
        {
            EnvVarSource::SecretsFile
        }
        EnvFileBody::Rejected(reason) => EnvVarSource::Missing {
            ignored: Some(reason),
        },
        EnvFileBody::Accepted(_) | EnvFileBody::Absent => EnvVarSource::Missing { ignored: None },
    }
}

fn load_env_file_body(path: &Path, warn: bool) -> EnvFileBody {
    match read_secrets_env_text(path, warn) {
        ReadEnvFile::Absent => EnvFileBody::Absent,
        ReadEnvFile::Rejected(reason) => EnvFileBody::Rejected(reason),
        ReadEnvFile::Text(raw) => EnvFileBody::Accepted(parse_secrets_env(&raw)),
    }
}

fn read_secrets_env_text(path: &Path, warn: bool) -> ReadEnvFile {
    let link_meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ReadEnvFile::Absent,
        Err(error) => {
            if warn {
                eprintln!("aicx: cannot stat {}: {error}", path.display());
            }
            return ReadEnvFile::Rejected("unreadable");
        }
    };
    if link_meta.file_type().is_symlink() {
        if warn {
            eprintln!(
                "aicx: ignoring {} because symlinks are not allowed for secrets.env",
                path.display()
            );
        }
        return ReadEnvFile::Rejected("symlink");
    }
    if !link_meta.is_file() {
        return ReadEnvFile::Absent;
    }
    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match open_opts.open(path) {
        Ok(file) => file,
        Err(error) => {
            if warn {
                eprintln!("aicx: cannot open {}: {error}", path.display());
            }
            return ReadEnvFile::Rejected("unreadable");
        }
    };
    let metadata = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => {
            if warn {
                eprintln!("aicx: cannot inspect {}: {error}", path.display());
            }
            return ReadEnvFile::Rejected("unreadable");
        }
    };
    if !metadata.is_file() {
        return ReadEnvFile::Absent;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            if warn {
                eprintln!(
                    "aicx: ignoring {} because group/other can read it; run `chmod 600 {}`",
                    path.display(),
                    path.display()
                );
            }
            return ReadEnvFile::Rejected("not mode 0600");
        }
    }
    let mut buf = Vec::new();
    if let Err(error) = file.take(MAX_SECRETS_ENV_BYTES + 1).read_to_end(&mut buf) {
        if warn {
            eprintln!("aicx: cannot read {}: {error}", path.display());
        }
        return ReadEnvFile::Rejected("unreadable");
    }
    if buf.len() as u64 > MAX_SECRETS_ENV_BYTES {
        if warn {
            eprintln!(
                "aicx: ignoring {} because it exceeds {} bytes",
                path.display(),
                MAX_SECRETS_ENV_BYTES
            );
        }
        return ReadEnvFile::Rejected("too large");
    }
    match String::from_utf8(buf) {
        Ok(raw) => ReadEnvFile::Text(raw),
        Err(_) => {
            if warn {
                eprintln!(
                    "aicx: ignoring {} because it is not valid UTF-8",
                    path.display()
                );
            }
            ReadEnvFile::Rejected("not utf-8")
        }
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

pub fn is_env_name(name: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_secrets_env_handles_comments_export_and_quotes() {
        let parsed = parse_secrets_env(
            "# comment\n\nexport FOO_API_KEY=\"val1\"\nBAR_TOKEN='val2'\nBAZ=plain\n1INVALID=nope\n",
        );
        assert_eq!(
            parsed,
            vec![
                ("FOO_API_KEY".to_string(), "val1".to_string()),
                ("BAR_TOKEN".to_string(), "val2".to_string()),
                ("BAZ".to_string(), "plain".to_string()),
            ]
        );
    }

    #[test]
    fn parse_secrets_env_does_not_treat_file_separator_as_whitespace() {
        // U+001C is not Unicode White_Space. Python str.strip removes it;
        // str::trim must leave the line unread so a later valid TOKEN wins.
        let parsed = parse_secrets_env("\u{001c}TOKEN=old\nTOKEN=visible\n");
        assert_eq!(parsed, vec![("TOKEN".to_string(), "visible".to_string())]);

        let spaced = parse_secrets_env(" \u{00a0}TOKEN=old\n");
        assert_eq!(spaced, vec![("TOKEN".to_string(), "old".to_string())]);

        let value = parse_secrets_env("TOKEN=\u{001c}old\n");
        assert_eq!(
            value,
            vec![("TOKEN".to_string(), "\u{001c}old".to_string())]
        );
    }

    #[cfg(unix)]
    #[test]
    fn env_var_source_requires_0600_and_never_returns_the_value() {
        use std::os::unix::fs::PermissionsExt;

        let env_name = "AICX_SECRETS_FILE_FIXTURE_KEY";
        let previous = std::env::var_os(env_name);
        unsafe { std::env::remove_var(env_name) };
        let dir = std::env::temp_dir().join(format!(
            "aicx-secrets-file-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("secrets.env");
        let fixture_val = "super-fixture-value";
        std::fs::write(&file, format!("{env_name}={fixture_val}\n")).unwrap();

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let loose = env_var_source(&dir, env_name);
        assert_eq!(
            loose,
            EnvVarSource::Missing {
                ignored: Some("not mode 0600")
            }
        );
        let loose_debug = format!("{loose:?}");
        assert!(!loose_debug.contains(fixture_val));

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(env_var_source(&dir, env_name), EnvVarSource::SecretsFile);

        let link_home = dir.join("linked-home");
        std::fs::create_dir_all(&link_home).unwrap();
        std::os::unix::fs::symlink(&file, link_home.join("secrets.env")).unwrap();
        assert_eq!(
            env_var_source(&link_home, env_name),
            EnvVarSource::Missing {
                ignored: Some("symlink")
            }
        );

        if let Some(value) = previous {
            unsafe { std::env::set_var(env_name, value) };
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
