//! Accepted `<AICX_HOME>/secrets.env` reader.
//!
//! The binaries load assignments into the process environment. Doctor only
//! asks whether a named key is present. Neither path prints a value.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::io::Read;
use std::path::Path;

const MAX_SECRETS_ENV_BYTES: u64 = 128 * 1024;

/// Where a configured API-key name resolves. The enum never carries a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKeyStatus {
    /// Non-empty value already in the process environment.
    ProcessEnv,
    /// Absent from the process environment and present in an accepted secrets file.
    SecretsFile,
    /// Not usable. `ignored` is a static reason when a secrets file was refused.
    Missing { ignored: Option<&'static str> },
    /// The process environment has the name set to an empty value.
    /// The file cannot override it, matching the startup loader.
    EmptyInProcess,
}

enum SecretsBody {
    Absent,
    Rejected(&'static str),
    Accepted(Vec<(String, String)>),
}

enum ReadSecrets {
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
pub fn for_each_accepted_secret(path: &Path, mut apply: impl FnMut(&str, &str)) {
    if let SecretsBody::Accepted(entries) = load_secrets_body(path, true) {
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
pub fn secret_key_status(home: &Path, env_name: &str) -> SecretKeyStatus {
    match std::env::var(env_name) {
        Ok(value) if !value.trim().is_empty() => return SecretKeyStatus::ProcessEnv,
        Ok(_) => return SecretKeyStatus::EmptyInProcess,
        Err(_) => {}
    }
    let path = crate::aicx_home::secrets_env_path(home);
    match load_secrets_body(&path, false) {
        SecretsBody::Accepted(entries)
            if entries
                .iter()
                .any(|(key, value)| key == env_name && !value.trim().is_empty()) =>
        {
            SecretKeyStatus::SecretsFile
        }
        SecretsBody::Rejected(reason) => SecretKeyStatus::Missing {
            ignored: Some(reason),
        },
        SecretsBody::Accepted(_) | SecretsBody::Absent => {
            SecretKeyStatus::Missing { ignored: None }
        }
    }
}

fn load_secrets_body(path: &Path, warn: bool) -> SecretsBody {
    match read_secrets_env_text(path, warn) {
        ReadSecrets::Absent => SecretsBody::Absent,
        ReadSecrets::Rejected(reason) => SecretsBody::Rejected(reason),
        ReadSecrets::Text(raw) => SecretsBody::Accepted(parse_secrets_env(&raw)),
    }
}

fn read_secrets_env_text(path: &Path, warn: bool) -> ReadSecrets {
    let link_meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ReadSecrets::Absent,
        Err(error) => {
            if warn {
                eprintln!("aicx: cannot stat {}: {error}", path.display());
            }
            return ReadSecrets::Rejected("unreadable");
        }
    };
    if link_meta.file_type().is_symlink() {
        if warn {
            eprintln!(
                "aicx: ignoring {} because symlinks are not allowed for secrets.env",
                path.display()
            );
        }
        return ReadSecrets::Rejected("symlink");
    }
    if !link_meta.is_file() {
        return ReadSecrets::Absent;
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
            return ReadSecrets::Rejected("unreadable");
        }
    };
    let metadata = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => {
            if warn {
                eprintln!("aicx: cannot inspect {}: {error}", path.display());
            }
            return ReadSecrets::Rejected("unreadable");
        }
    };
    if !metadata.is_file() {
        return ReadSecrets::Absent;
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
            return ReadSecrets::Rejected("not mode 0600");
        }
    }
    let mut buf = Vec::new();
    if let Err(error) = file.take(MAX_SECRETS_ENV_BYTES + 1).read_to_end(&mut buf) {
        if warn {
            eprintln!("aicx: cannot read {}: {error}", path.display());
        }
        return ReadSecrets::Rejected("unreadable");
    }
    if buf.len() as u64 > MAX_SECRETS_ENV_BYTES {
        if warn {
            eprintln!(
                "aicx: ignoring {} because it exceeds {} bytes",
                path.display(),
                MAX_SECRETS_ENV_BYTES
            );
        }
        return ReadSecrets::Rejected("too large");
    }
    match String::from_utf8(buf) {
        Ok(raw) => ReadSecrets::Text(raw),
        Err(_) => {
            if warn {
                eprintln!(
                    "aicx: ignoring {} because it is not valid UTF-8",
                    path.display()
                );
            }
            ReadSecrets::Rejected("not utf-8")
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

    #[cfg(unix)]
    #[test]
    fn secret_key_status_requires_0600_and_never_returns_the_value() {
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
        let secret = "super-secret-fixture-value";
        std::fs::write(&file, format!("{env_name}={secret}\n")).unwrap();

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let loose = secret_key_status(&dir, env_name);
        assert_eq!(
            loose,
            SecretKeyStatus::Missing {
                ignored: Some("not mode 0600")
            }
        );
        assert!(
            !format!("{loose:?}").contains(secret),
            "status leaked the fixture value: {loose:?}"
        );

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            secret_key_status(&dir, env_name),
            SecretKeyStatus::SecretsFile
        );

        let link_home = dir.join("linked-home");
        std::fs::create_dir_all(&link_home).unwrap();
        std::os::unix::fs::symlink(&file, link_home.join("secrets.env")).unwrap();
        assert_eq!(
            secret_key_status(&link_home, env_name),
            SecretKeyStatus::Missing {
                ignored: Some("symlink")
            }
        );

        if let Some(value) = previous {
            unsafe { std::env::set_var(env_name, value) };
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
