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
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::io::Read;
use std::path::Path;

const MAX_SECRETS_ENV_BYTES: u64 = 128 * 1024;

/// Load `<AICX_HOME>/secrets.env` into the process environment.
///
/// Contract:
/// - absent file: silent no-op;
/// - Unix: symlinks and files readable by group or others (`mode & 0o077 != 0`)
///   are refused with one warning naming the path and `chmod 600`;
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
    load_secrets_env_from(&aicx::aicx_home::secrets_env_path(&home));
}

fn read_secrets_env_text(path: &Path) -> Option<String> {
    let link_meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            eprintln!("aicx: cannot stat {}: {error}", path.display());
            return None;
        }
    };
    if link_meta.file_type().is_symlink() {
        eprintln!(
            "aicx: ignoring {} because symlinks are not allowed for secrets.env",
            path.display()
        );
        return None;
    }
    if !link_meta.is_file() {
        return None;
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
            eprintln!("aicx: cannot open {}: {error}", path.display());
            return None;
        }
    };
    let metadata = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => {
            eprintln!("aicx: cannot inspect {}: {error}", path.display());
            return None;
        }
    };
    if !metadata.is_file() {
        return None;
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
            return None;
        }
    }
    let mut buf = Vec::new();
    if let Err(error) = file.take(MAX_SECRETS_ENV_BYTES + 1).read_to_end(&mut buf) {
        eprintln!("aicx: cannot read {}: {error}", path.display());
        return None;
    }
    if buf.len() as u64 > MAX_SECRETS_ENV_BYTES {
        eprintln!(
            "aicx: ignoring {} because it exceeds {} bytes",
            path.display(),
            MAX_SECRETS_ENV_BYTES
        );
        return None;
    }
    match String::from_utf8(buf) {
        Ok(raw) => Some(raw),
        Err(_) => {
            eprintln!(
                "aicx: ignoring {} because it is not valid UTF-8",
                path.display()
            );
            None
        }
    }
}

fn load_secrets_env_from(path: &Path) {
    let Some(raw) = read_secrets_env_text(path) else {
        return;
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
    fn read_secrets_env_text_enforces_0600_and_rejects_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "aicx-secrets-env-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("secrets.env");
        std::fs::write(&file, "TEST_SECRET_KEY=ok\n").unwrap();

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_secrets_env_text(&file).is_none());

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_secrets_env_text(&file).as_deref(),
            Some("TEST_SECRET_KEY=ok\n")
        );

        let link = dir.join("link.env");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_secrets_env_text(&link).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
