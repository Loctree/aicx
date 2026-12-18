//! `<AICX_HOME>/secrets.env` loader for the `aicx` and `aicx-mcp` binaries.
//!
//! Acceptance rules (mode `0600`, no symlinks, `KEY=VALUE` parsing) live in
//! [`aicx::secrets_file`] so doctor can ask whether a key name is present
//! without a second copy of those rules. This module only applies the
//! accepted pairs to the process environment.
//!
//! Values are never printed.
//!
//! Must be the first call in `main()`, before any thread exists: mutating
//! the environment is only sound while the process is single-threaded.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::path::Path;

/// Load `<AICX_HOME>/secrets.env` into the process environment.
///
/// Absent file: silent no-op. A refused file prints one warning from the
/// shared reader and sets nothing. An explicit environment value always
/// wins over the file.
pub fn load_secrets_env() {
    let Ok(home) = aicx::aicx_home::resolve() else {
        return;
    };
    load_secrets_env_from(&aicx::aicx_home::secrets_env_path(&home));
}

fn load_secrets_env_from(path: &Path) {
    aicx::secrets_file::for_each_accepted_entry(path, |key, value| {
        if std::env::var_os(key).is_some() {
            return;
        }
        // SAFETY: `load_secrets_env` is the first call in `main()`, before any
        // thread exists, so no other thread can read or write the environment
        // concurrently. The shared parser guarantees a non-empty key made of
        // `[A-Za-z_][A-Za-z0-9_]*` and a value without NUL, the only inputs
        // `set_var` rejects by panicking.
        unsafe { std::env::set_var(key, value) };
        aicx::secrets_file::record_loaded_env_name(path, key);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_secrets_env_preserves_file_provenance_and_inherited_env_authority() {
        let file_var = "AICX_SECRETS_ENV_LOADED_ONLY_TEST";
        let inherited_var = "AICX_SECRETS_ENV_INHERITED_TEST";
        let prev_file = std::env::var_os(file_var);
        let prev_inherited = std::env::var_os(inherited_var);
        unsafe {
            std::env::remove_var(file_var);
            std::env::set_var(inherited_var, "inherited-from-shell");
        }

        let dir = std::env::temp_dir().join(format!(
            "aicx-secrets-env-provenance-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("secrets.env");
        std::fs::write(
            &file,
            format!("{file_var}=from-file\n{inherited_var}=from-file-ignored\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        load_secrets_env_from(&file);

        assert_eq!(std::env::var(file_var).as_deref(), Ok("from-file"));
        assert_eq!(
            std::env::var(inherited_var).as_deref(),
            Ok("inherited-from-shell")
        );
        assert_eq!(
            aicx::secrets_file::env_var_source(&dir, file_var),
            aicx::secrets_file::EnvVarSource::SecretsFile
        );
        assert_eq!(
            aicx::secrets_file::env_var_source(&dir, inherited_var),
            aicx::secrets_file::EnvVarSource::ProcessEnv
        );

        unsafe {
            match prev_file {
                Some(v) => std::env::set_var(file_var, v),
                None => std::env::remove_var(file_var),
            }
            match prev_inherited {
                Some(v) => std::env::set_var(inherited_var, v),
                None => std::env::remove_var(inherited_var),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
