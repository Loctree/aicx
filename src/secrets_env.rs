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
    aicx::secrets_file::for_each_accepted_secret(path, |key, value| {
        if std::env::var_os(key).is_some() {
            return;
        }
        // SAFETY: `load_secrets_env` is the first call in `main()`, before any
        // thread exists, so no other thread can read or write the environment
        // concurrently. The shared parser guarantees a non-empty key made of
        // `[A-Za-z_][A-Za-z0-9_]*` and a value without NUL, the only inputs
        // `set_var` rejects by panicking.
        unsafe { std::env::set_var(key, value) };
    });
}
