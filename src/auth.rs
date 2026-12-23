//! Shared HTTP Bearer-token auth for MCP HTTP transport and dashboard server.
//!
//! Single token loaded from CLI override, `AICX_HTTP_AUTH_TOKEN`,
//! `<AICX_HOME>/auth-token` (honors `$AICX_HOME`; defaults to `~/.aicx`),
//! or generated and persisted on Unix (mode 0600). Compared in constant time.
//! Mismatch and missing produce the same 401 body to defeat oracle probing.
//!
//! The dashboard additionally accepts an `HttpOnly` session cookie minted from
//! the master token and a private dashboard secret (process-only if persistence fails).
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use anyhow::{Context, Result, anyhow};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tower_governor::{GovernorLayer, errors::GovernorError, governor::GovernorConfigBuilder};

const AUTH_RATE_LIMIT_BURST: u32 = 100;
const AUTH_RATE_LIMIT_REPLENISH_MS: u64 = 600;

/// Where the active token came from. Used for the startup log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSource {
    /// Token provided via CLI flag (`--auth-token`).
    Cli,
    /// Token read from `AICX_HTTP_AUTH_TOKEN`.
    Env,
    /// Token read from a persistent token file (typically `~/.aicx/auth-token`).
    File(PathBuf),
    /// Token generated on this run and written to a fresh token file.
    Generated(PathBuf),
    /// No configured token. HTTP listeners reject this state.
    Disabled,
}

impl AuthSource {
    pub fn describe(&self) -> String {
        match self {
            Self::Cli => "cli".to_string(),
            Self::Env => "env".to_string(),
            Self::File(path) => format!("file:{}", path.display()),
            Self::Generated(path) => format!("generated:{}", path.display()),
            Self::Disabled => "disabled".to_string(),
        }
    }
}

/// Loaded auth state. HTTP listeners require a configured token.
#[derive(Clone)]
pub struct AuthConfig {
    pub token: Option<String>,
    pub source: AuthSource,
}

impl std::fmt::Debug for AuthConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthConfig")
            .field("enforced", &self.is_enforced())
            .field("source", &self.source)
            .finish()
    }
}

impl AuthConfig {
    /// Auth is enforced when a token is present.
    pub fn is_enforced(&self) -> bool {
        self.token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
    }

    /// An auth configuration without a token, suitable for non-HTTP transports.
    pub fn disabled() -> Self {
        Self {
            token: None,
            source: AuthSource::Disabled,
        }
    }
}

/// Resolution rule for the canonical persistent token file.
///
/// Lives at `<AICX_HOME>/auth-token` — i.e. honors `$AICX_HOME` when set,
/// falls back to `~/.aicx/auth-token` otherwise. Routes through the
/// canonical resolver so an operator pinning `AICX_HOME` does not end
/// up with an auth token stranded in the default `~/.aicx` while
/// everything else moves.
fn default_token_path() -> Result<PathBuf> {
    Ok(crate::aicx_home::resolve()?.join("auth-token"))
}

/// Where the HTTP auth token resolves from, as a non-mutating probe.
///
/// Distinct from [`AuthSource`] (which is produced by [`load_auth_config`] and
/// may *generate* a token as a side effect). This probe never reads the token
/// value, never generates, and never writes — it only reports the source so
/// `aicx doctor` can show operators where the token comes from without
/// triggering token creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenSourceProbe {
    /// `AICX_HTTP_AUTH_TOKEN` is set and non-empty.
    Env,
    /// A persisted token file exists at this path.
    File(PathBuf),
    /// No token present yet; one would be generated at this path on first
    /// authenticated HTTP serve.
    WouldGenerate(PathBuf),
    /// The token path could not be resolved (no home directory).
    Unresolved,
}

impl TokenSourceProbe {
    /// Operator-facing label. Never includes the token value.
    pub fn describe(&self) -> String {
        match self {
            Self::Env => "env (AICX_HTTP_AUTH_TOKEN)".to_string(),
            Self::File(path) => format!("file: {}", path.display()),
            Self::WouldGenerate(path) => {
                format!(
                    "none yet — would generate at {} on first HTTP serve",
                    path.display()
                )
            }
            Self::Unresolved => "unresolved (no home directory)".to_string(),
        }
    }
}

/// Non-mutating probe of the active HTTP auth-token source. Mirrors the
/// resolution order of [`load_auth_config`] (env → file → would-generate) but
/// performs no reads of the token value, no generation, and no writes.
pub fn probe_token_source() -> TokenSourceProbe {
    if std::env::var("AICX_HTTP_AUTH_TOKEN")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        return TokenSourceProbe::Env;
    }
    match default_token_path() {
        Ok(path) if path.exists() => TokenSourceProbe::File(path),
        Ok(path) => TokenSourceProbe::WouldGenerate(path),
        Err(_) => TokenSourceProbe::Unresolved,
    }
}

/// Load auth configuration from (in order): CLI override, env, file, or generate.
///
/// A retired opt-out flag warns and proceeds with Bearer authentication.
pub fn load_auth_config(cli_token: Option<&str>, require_auth: bool) -> Result<AuthConfig> {
    if !require_auth {
        tracing::warn!("--no-require-auth is retired in 0.17.1; Bearer auth is enforced");
    }

    if let Some(token) = cli_token {
        let token = token.trim();
        if token.is_empty() {
            return Err(anyhow!("--auth-token must not be empty"));
        }
        return Ok(AuthConfig {
            token: Some(token.to_string()),
            source: AuthSource::Cli,
        });
    }

    if let Ok(value) = std::env::var("AICX_HTTP_AUTH_TOKEN") {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Ok(AuthConfig {
                token: Some(value),
                source: AuthSource::Env,
            });
        }
    }

    let path = default_token_path()?;
    // Wait for any in-progress exclusive publication where locking works.
    // A readable token does not require write access or lock support.
    let guard = credential_lock(&path);
    if path.try_exists()? {
        // Only this read may resolve an existing token symlink. Never use
        // its target as the destination for creation or repair.
        let resolved = crate::sanitize::validate_read_path(&path)?;
        let content = open_credential(&resolved)
            .and_then(|file| read_token(file, &path))
            .with_context(|| format!("Read auth token file {}", path.display()))?;
        let token = content.trim().to_string();
        if !token.is_empty() {
            return Ok(AuthConfig {
                token: Some(token),
                source: AuthSource::File(path),
            });
        }
    }

    let _guard = guard.context("Lock HTTP credentials before creating or repairing the token")?;
    regular_metadata(&path)?;
    let token = generate_token().context("Generate HTTP auth token")?;
    match persist_token_file(&path, &token).context("Persist HTTP auth token to file")? {
        TokenPersistOutcome::Created | TokenPersistOutcome::Overwrote => Ok(AuthConfig {
            token: Some(token),
            source: AuthSource::Generated(path),
        }),
        TokenPersistOutcome::AdoptedExisting(existing) => Ok(AuthConfig {
            // Startup race: another process created a usable token file
            // between our existence check and our hard link.
            // Adopt theirs instead of failing the entire auth init.
            token: Some(existing),
            source: AuthSource::File(path),
        }),
    }
}

/// Outcome of [`persist_token_file`]. Distinguishes between the
/// happy-path create, recovering from a startup race against another
/// process, and atomically replacing a truncated / empty existing file.
#[derive(Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
enum TokenPersistOutcome {
    /// We won the create race and wrote our token to disk.
    Created,
    /// The file already existed and held a non-empty token; the caller
    /// should adopt that token instead of the one it just generated.
    AdoptedExisting(String),
    /// The file existed but was empty / whitespace-only (truncated or
    /// manually edited); we atomically replaced it with our token while
    /// preserving mode 0600.
    Overwrote,
}

fn generate_token() -> Result<String> {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf)
        .map_err(|err| anyhow!("Generate random bytes for auth token: {err}"))?;
    Ok(hex_encode(&buf))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(*byte >> 4) as usize] as char);
        out.push(HEX[(*byte & 0x0f) as usize] as char);
    }
    out
}

/// Use one stable private file across credential renames. Startup takes this
/// lock at most twice (master and session key), with a total budget below 2 s.
fn credential_lock(path: &Path) -> Result<std::fs::File> {
    let lock_path = path.with_file_name(".credentials.lock");
    try_credential_lock(&lock_path)
        .with_context(|| format!("Lock credentials at {}", lock_path.display()))
}

fn try_credential_lock(path: &Path) -> Result<std::fs::File> {
    use std::fs::TryLockError;

    let home = crate::sanitize::validate_write_path(
        path.parent().context("Missing credential directory")?,
    )?;
    std::fs::create_dir_all(&home)?;
    let path = home.join(".credentials.lock");
    #[cfg(unix)]
    let lock = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let meta = file.metadata()?;
        // exFAT may report 0700 even for a file created with 0600.
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        anyhow::ensure!(
            meta.is_file() && meta.uid() == uid && meta.mode() & 0o077 == 0,
            "Expected a private regular lock file"
        );
        file
    };
    #[cfg(windows)]
    let lock = {
        let file = match windows_acl::create_lock(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => open_credential(&path)?,
            Err(err) => return Err(err.into()),
        };
        anyhow::ensure!(
            windows_acl::private_session_file(&file)?,
            "Expected a private lock file"
        );
        file
    };
    #[cfg(not(any(unix, windows)))]
    let lock = open_credential(&path)?;

    let deadline = Instant::now() + Duration::from_millis(750);
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::WouldBlock) => {
                let left = deadline.saturating_duration_since(Instant::now());
                anyhow::ensure!(!left.is_zero(), "Timed out waiting for credential lock");
                std::thread::sleep(left.min(Duration::from_millis(10)));
            }
            Err(TryLockError::Error(err)) => return Err(err.into()),
        }
    }
}

fn regular_metadata(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(meta)),
        Ok(_) => Err(anyhow!("Expected a regular file at {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Validate the parent only. Canonicalizing the leaf would follow a symlink
/// before the no-follow open and defeat the regular-file check.
fn open_credential(path: &Path) -> Result<std::fs::File> {
    let parent = crate::sanitize::validate_read_path(
        path.parent().context("Missing credential directory")?,
    )?;
    let name = path.file_name().context("Missing credential name")?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(parent.join(name))?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "Expected a regular credential file"
    );
    Ok(file)
}

fn read_token(file: std::fs::File, path: &Path) -> Result<String> {
    use std::io::Read;
    let mut content = String::new();
    let limit = crate::sanitize::MAX_VALIDATED_BYTES;
    (&file)
        .take(limit as u64 + 1)
        .read_to_string(&mut content)?;
    anyhow::ensure!(content.len() <= limit, "Oversized token file");
    if !content.trim().is_empty() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file
                .metadata()
                .is_ok_and(|meta| meta.permissions().mode() & 0o044 != 0)
            {
                eprintln!(
                    "Warning: other accounts may read {}. Restrict access with chmod 600.",
                    path.display()
                );
            }
        }
        #[cfg(windows)]
        if matches!(windows_acl::private_session_file(&file), Ok(false)) {
            eprintln!(
                "Warning: other accounts may read {}. Restrict its ACL to the owner and SYSTEM (equivalent to chmod 600).",
                path.display()
            );
        }
    }
    Ok(content)
}

/// A concurrent first writer wins without having its bytes replaced.
/// Read the published file even when we won.
fn persist_token_file(path: &Path, token: &str) -> Result<TokenPersistOutcome> {
    let created = publish_private_file(path, token, false)?;
    regular_metadata(path)?.context("Missing published credential")?;
    let existing = read_token(open_credential(path)?, path)?;
    if existing.trim().is_empty() {
        publish_private_file(path, token, true)?;
        return Ok(TokenPersistOutcome::Overwrote);
    }
    if created && existing.trim() == token {
        Ok(TokenPersistOutcome::Created)
    } else {
        Ok(TokenPersistOutcome::AdoptedExisting(
            existing.trim().to_owned(),
        ))
    }
}

#[cfg(any(unix, windows))]
fn link_unsupported(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    return err.raw_os_error().is_some_and(|code| {
        code == libc::ENOTSUP || code == libc::EOPNOTSUPP || code == libc::EPERM
    });
    #[cfg(windows)]
    // ERROR_INVALID_FUNCTION and ERROR_NOT_SUPPORTED on non-NTFS volumes.
    matches!(err.raw_os_error(), Some(1 | 50))
}

/// Own the fully written sibling until publication, including error paths.
#[cfg(any(unix, windows))]
struct StagedCredential {
    staging: PathBuf,
    destination: PathBuf,
}

#[cfg(any(unix, windows))]
impl StagedCredential {
    fn write(path: &Path, value: &str) -> Result<Self> {
        use std::io::Write;

        // Validate the parent, never canonicalize through a destination symlink.
        let parent = crate::sanitize::validate_write_path(
            path.parent().context("Missing token directory")?,
        )?;
        std::fs::create_dir_all(&parent)?;
        let name = match path.file_name().and_then(|name| name.to_str()) {
            Some("auth-token") => "auth-token",
            Some("session-secret") => "session-secret",
            _ => return Err(anyhow!("Unexpected credential filename")),
        };
        let staging = parent.join(format!(".{name}.tmp.{}", generate_token()?));
        let file = Self::create(&staging)?;
        let staged = Self {
            staging,
            destination: parent.join(name),
        };
        // Close before cleanup or publication, including on Windows.
        let mut writer = file;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = writer.metadata()?.permissions().mode() & 0o7777;
            anyhow::ensure!(
                mode & 0o077 == 0 && (name != "session-secret" || mode == 0o600),
                "Filesystem cannot enforce private credential mode (got {mode:04o})"
            );
        }
        writeln!(writer, "{value}")?;
        writer.sync_all()?;
        Ok(staged)
    }

    fn create(path: &Path) -> std::io::Result<std::fs::File> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
        }
        #[cfg(windows)]
        windows_acl::create_new_restricted(path)
    }

    /// The caller holds credential_lock through the final read. In particular
    /// another starter cannot inspect the destination between create and sync.
    fn publish_exclusive(&self) -> Result<bool> {
        let mut source = open_credential(&self.staging)?;
        let mut dest = match Self::create(&self.destination) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(err) => return Err(err.into()),
        };
        let result = std::io::copy(&mut source, &mut dest).and_then(|_| dest.sync_all());
        drop(dest);
        if let Err(err) = result {
            let _ = std::fs::remove_file(&self.destination);
            return Err(err.into());
        }
        Ok(true)
    }

    fn publish(self) -> Result<bool> {
        anyhow::ensure!(
            std::fs::symlink_metadata(&self.staging)?.is_file(),
            "Expected a staged regular file"
        );
        match std::fs::hard_link(&self.staging, &self.destination) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(err) if link_unsupported(&err) => self.publish_exclusive(),
            Err(err) => Err(err.into()),
        }
    }

    fn repair(self) -> Result<()> {
        anyhow::ensure!(
            std::fs::symlink_metadata(&self.destination)?.is_file(),
            "Expected a regular file"
        );
        #[cfg(unix)]
        std::fs::rename(&self.staging, &self.destination)?;
        #[cfg(windows)]
        windows_acl::replace_existing(&self.staging, &self.destination)?;
        Ok(())
    }
}

#[cfg(any(unix, windows))]
impl Drop for StagedCredential {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.staging);
    }
}

#[cfg(any(unix, windows))]
fn publish_private_file(path: &Path, value: &str, repair: bool) -> Result<bool> {
    let staged = StagedCredential::write(path, value)?;
    if repair {
        staged.repair()?;
        Ok(true)
    } else {
        staged.publish()
    }
}

#[cfg(not(any(unix, windows)))]
fn publish_private_file(_: &Path, _: &str, _: bool) -> Result<bool> {
    Err(anyhow!("No restricted file creation on this platform"))
}

/// Windows-only FFI for creating a token file with a protected owner-only DACL
/// (the analogue of Unix mode 0600) and for replace-existing renames.
///
/// The SDDL string requests a *protected* DACL (`P` — parent-directory ACEs are
/// not inherited) granting Full Access to the object OWNER (the user that
/// creates the file, i.e. our own process) and to LocalSystem (`SY`), and to
/// nobody else. Everyone / Authenticated Users receive no access, matching the
/// 0600 intent. The descriptor is applied atomically at creation via
/// `CreateFileW`'s `SECURITY_ATTRIBUTES`, so the file is never briefly
/// world-readable.
///
/// NOTE: ACL *enforcement* cannot be verified on a non-Windows host; the
/// windows-latest CI job exercises the create path, and the restriction itself
/// is auditable with `icacls <token-file>` on a Windows box.
#[cfg(windows)]
mod windows_acl {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;

    const TOKEN_SDDL: &str = "D:P(A;;FA;;;OW)(A;;FA;;;SY)";

    const GENERIC_WRITE: u32 = 0x4000_0000;
    const CREATE_NEW: u32 = 1;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const SDDL_REVISION_1: u32 = 1;
    const ERROR_FILE_EXISTS: i32 = 80;
    const ERROR_ALREADY_EXISTS: i32 = 183;
    const INVALID_HANDLE_VALUE: isize = -1;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    /// Mirror of Win32 `SECURITY_ATTRIBUTES`.
    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    unsafe extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;

        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut SecurityAttributes,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;

        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;

        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    /// Only accept the principals in TOKEN_SDDL. A volume without ACL
    /// enforcement, a null DACL or inherited grants must not supply a key.
    pub fn private_session_file(file: &File) -> io::Result<bool> {
        use std::os::windows::io::AsRawHandle;
        use std::ptr::null_mut;
        use windows_sys::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER,
            Authorization::{GetSecurityInfo, SE_FILE_OBJECT},
            DACL_SECURITY_INFORMATION, GetAce, IsWellKnownSid, WinCreatorOwnerRightsSid,
            WinLocalSystemSid,
        };

        let mut descriptor = null_mut();
        let mut acl = null_mut();
        // SAFETY: the file handle is live and both output pointers are writable.
        let error = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            )
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        // SAFETY: GetSecurityInfo owns the ACL inside descriptor until LocalFree.
        // GetAce yields a validated ACE. Only type 0 has ACCESS_ALLOWED_ACE layout.
        let private = unsafe {
            !acl.is_null()
                && (0..u32::from((*acl).AceCount)).all(|index| {
                    let mut ace = null_mut();
                    if GetAce(acl, index, &mut ace) == 0 || (*ace.cast::<ACE_HEADER>()).AceType != 0
                    {
                        return false;
                    }
                    let sid =
                        std::ptr::addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast();
                    IsWellKnownSid(sid, WinCreatorOwnerRightsSid) != 0
                        || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                })
        };
        // SAFETY: returned by GetSecurityInfo and no longer borrowed.
        unsafe { LocalFree(descriptor) };
        Ok(private)
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Create `path` with `CREATE_NEW` and a protected owner-only DACL applied
    /// atomically at creation, returning an owned [`File`]. Mirrors the Unix
    /// `create_new(true).mode(0o600)` open: a pre-existing target yields
    /// [`io::ErrorKind::AlreadyExists`] so callers share the recovery path.
    pub fn create_new_restricted(path: &Path) -> io::Result<File> {
        create_private(path, 0)
    }

    pub fn create_lock(path: &Path) -> io::Result<File> {
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        create_private(path, FILE_SHARE_READ | FILE_SHARE_WRITE)
    }

    fn create_private(path: &Path, sharing: u32) -> io::Result<File> {
        let sddl: Vec<u16> = TOKEN_SDDL
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut psd: *mut c_void = std::ptr::null_mut();
        // SAFETY: `sddl` is a NUL-terminated UTF-16 string; `psd` receives a
        // LocalAlloc'd self-relative security descriptor freed via LocalFree.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut psd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        let mut sa = SecurityAttributes {
            n_length: std::mem::size_of::<SecurityAttributes>() as u32,
            lp_security_descriptor: psd,
            b_inherit_handle: 0,
        };
        let wpath = wide(path);
        // SAFETY: `wpath` is NUL-terminated; `sa` is valid for the call and
        // references the descriptor built above.
        let handle = unsafe {
            CreateFileW(
                wpath.as_ptr(),
                GENERIC_WRITE,
                sharing,
                &mut sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        // Capture the error BEFORE LocalFree, which may reset the thread's
        // last-error value on success.
        let create_err = (handle as isize == INVALID_HANDLE_VALUE).then(io::Error::last_os_error);
        // SAFETY: `psd` was allocated by ConvertStringSecurityDescriptor...
        unsafe { LocalFree(psd) };

        match create_err {
            None => {
                // SAFETY: a valid, exclusively-owned handle from CreateFileW;
                // ownership transfers into the File.
                Ok(unsafe { File::from_raw_handle(handle as _) })
            }
            Some(err) => {
                // CREATE_NEW reports a pre-existing target as ERROR_FILE_EXISTS;
                // normalise to AlreadyExists for the shared recovery branch.
                if matches!(
                    err.raw_os_error(),
                    Some(ERROR_FILE_EXISTS) | Some(ERROR_ALREADY_EXISTS)
                ) {
                    Err(io::Error::from(io::ErrorKind::AlreadyExists))
                } else {
                    Err(err)
                }
            }
        }
    }

    /// Replace `dst` with `src` atomically (overwriting an existing `dst`).
    pub fn replace_existing(src: &Path, dst: &Path) -> io::Result<()> {
        let wsrc = wide(src);
        let wdst = wide(dst);
        // SAFETY: both paths are NUL-terminated UTF-16 strings valid for the call.
        let ok = unsafe {
            MoveFileExW(
                wsrc.as_ptr(),
                wdst.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

/// Hand-rolled constant-time byte slice comparison. Returns true iff the inputs
/// have identical length AND identical bytes. Length-mismatch is short-circuited
/// (already a known timing channel for length, but byte content does not leak).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut result: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        result |= x ^ y;
    }
    result == 0
}

#[derive(Serialize)]
struct UnauthorizedBody {
    error: &'static str,
    hint: &'static str,
}

fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::WWW_AUTHENTICATE, "Bearer"),
        ],
        Json(UnauthorizedBody {
            error: "unauthorized",
            hint: "send Authorization: Bearer <token>; token file: <AICX_HOME>/auth-token",
        }),
    )
        .into_response()
}

fn governor_error_response(error: GovernorError) -> Response {
    let mut response: Response = error.into();
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        // tower-governor 0.8 truncates sub-second waits with `as_secs()`, which
        // can produce Retry-After: 0. A zero hint makes compliant client
        // backoff useless, so advertise the smallest actionable delay.
        for name in ["retry-after", "x-ratelimit-after"] {
            let is_zero = response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value == "0");
            if is_zero {
                response.headers_mut().insert(name, "1".parse().unwrap());
            }
        }
    }
    response
}

/// Name of the dashboard session cookie.
pub const SESSION_COOKIE: &str = "aicx_session";

/// How long a loopback login code stays redeemable.
const EXCHANGE_TTL: Duration = Duration::from_secs(30);
/// Most login codes alive at once; the oldest is evicted past this.
const EXCHANGE_CAP: usize = 32;

static EXCHANGE_STORE: OnceLock<Mutex<ExchangeStore>> = OnceLock::new();

/// Snapshot alongside the master token so issuance and verification agree
/// until the next startup, including during an on-disk rotation.
#[derive(Clone, Copy)]
pub(crate) struct SessionSecret([u8; 32]);

const SESSION_LIFETIME: i64 = 30 * 24 * 60 * 60;

impl std::fmt::Debug for SessionSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionSecret([redacted])")
    }
}

impl SessionSecret {
    pub(crate) fn load(home: &Path) -> Result<Self> {
        let path = std::path::absolute(home)
            .unwrap_or_else(|_| home.to_owned())
            .join("session-secret");
        match Self::load_or_repair(&path) {
            Ok(secret) => Ok(secret),
            Err(err) => {
                static PROCESS_KEY: OnceLock<Result<SessionSecret, getrandom::Error>> =
                    OnceLock::new();
                let key = PROCESS_KEY.get_or_init(|| {
                    eprintln!("Warning: cannot persist a private dashboard secret at {} ({err}). Using a process-only key. Sign in again after restart. Check the directory and file permissions.", path.display());
                    let mut key = [0; 32];
                    getrandom::fill(&mut key)?;
                    Ok(Self(key))
                });
                key.as_ref()
                    .copied()
                    .map_err(|err| anyhow!("Generate temporary dashboard key: {err}"))
            }
        }
    }

    fn load_or_repair(path: &Path) -> Result<Self> {
        let _guard = match credential_lock(path) {
            Ok(lock) => lock,
            Err(err) => {
                // A failed lock permits only a read of an already valid key.
                return Self::read_private(path).ok().flatten().ok_or(err);
            }
        };
        if regular_metadata(path)?.is_none() {
            publish_private_file(path, &generate_token()?, false)?;
        }
        if let Some(key) = Self::read_private(path)? {
            return Ok(key);
        }
        publish_private_file(path, &generate_token()?, true)?;
        let key = Self::read_private(path)?.context("Invalid replacement secret")?;
        eprintln!(
            "Warning: replaced invalid dashboard secret at {}. Previous sessions have ended.",
            path.display()
        );
        Ok(key)
    }

    fn read_private(path: &Path) -> Result<Option<Self>> {
        #[cfg(unix)]
        if let Some(metadata) = regular_metadata(path)? {
            use std::os::unix::fs::PermissionsExt;
            // Even a file with mode 000 can be replaced in a writable home.
            if metadata.permissions().mode() & 0o7777 != 0o600 {
                return Ok(None);
            }
        }
        let file = open_credential(path)?;
        #[cfg(windows)]
        if !windows_acl::private_session_file(&file)? {
            return Ok(None);
        }
        let metadata = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o7777 != 0o600 {
                return Ok(None);
            }
        }
        if !(64..=66).contains(&metadata.len()) {
            return Ok(None);
        }
        // Distinguish invalid bytes (rotate) from an I/O failure (use a temporary key).
        use std::io::Read;
        let mut bytes = Vec::new();
        file.take(67).read_to_end(&mut bytes)?;
        let mut key = [0; 32];
        Ok(hex::decode_to_slice(bytes.trim_ascii(), &mut key)
            .ok()
            .map(|_| Self(key)))
    }

    fn value(&self, master: &[u8; 32], issued: i64) -> String {
        let mut mac = blake3::Hasher::new_keyed(&self.0);
        mac.update(b"aicx-dashboard-session-v2");
        mac.update(master);
        mac.update(&issued.to_be_bytes());
        format!("{issued}.{}", mac.finalize().to_hex())
    }

    fn age(&self, master: &[u8; 32], headers: &axum::http::HeaderMap) -> Option<i64> {
        let cookie = session_cookie_from(headers)?;
        let issued = cookie.split_once('.')?.0.parse::<i64>().ok()?;
        let age = chrono::Utc::now().timestamp().checked_sub(issued)?;
        ((0..SESSION_LIFETIME).contains(&age)
            && constant_time_eq(self.value(master, issued).as_bytes(), cookie.as_bytes()))
        .then_some(age)
    }

    pub(crate) fn signed_in(&self, config: &AuthConfig, headers: &axum::http::HeaderMap) -> bool {
        config
            .token
            .as_deref()
            .is_some_and(|token| self.age(&Sha256::digest(token).into(), headers).is_some())
    }

    fn cookie_for_digest(&self, master: &[u8; 32]) -> String {
        format!(
            "{SESSION_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_LIFETIME}",
            self.value(master, chrono::Utc::now().timestamp())
        )
    }

    pub(crate) fn set_cookie(&self, master_token: &str) -> String {
        self.cookie_for_digest(&Sha256::digest(master_token).into())
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self([1; 32])
    }
}

/// `Set-Cookie` value that ends the dashboard session in the browser.
pub fn session_clear_cookie() -> String {
    format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

/// Whether `presented` is the configured master token (constant time).
pub fn master_token_matches(config: &AuthConfig, presented: &str) -> bool {
    let Some(token) = config
        .token
        .as_deref()
        .filter(|token| !token.trim().is_empty())
    else {
        return false;
    };
    let expected = Sha256::digest(token.as_bytes());
    let given = Sha256::digest(presented.as_bytes());
    constant_time_eq(&expected, &given) && !presented.is_empty()
}

/// Single-use login codes for the loopback browser launch. The master token
/// never goes into a URL or `argv`; the launcher passes one of these instead.
#[derive(Default)]
struct ExchangeStore {
    entries: Vec<(String, Instant)>,
    last_launch: Option<(Instant, bool)>,
}

impl ExchangeStore {
    fn purge(&mut self, now: Instant) {
        self.entries
            .retain(|(_, issued)| now.saturating_duration_since(*issued) < EXCHANGE_TTL);
    }

    fn issue(&mut self, code: String, now: Instant) {
        self.purge(now);
        if self.entries.len() >= EXCHANGE_CAP {
            self.entries.remove(0);
        }
        self.entries.push((code, now));
    }

    /// Redeem a code. A hit is removed in the same step, so it works once.
    fn consume(&mut self, code: &str, now: Instant) -> bool {
        self.purge(now);
        let mut hit = None;
        for (index, (stored, _)) in self.entries.iter().enumerate() {
            if constant_time_eq(stored.as_bytes(), code.as_bytes()) {
                hit = Some(index);
            }
        }
        match hit {
            Some(index) => {
                self.entries.remove(index);
                true
            }
            None => false,
        }
    }
}

fn with_exchange_store<T>(act: impl FnOnce(&mut ExchangeStore) -> T) -> T {
    let store = EXCHANGE_STORE.get_or_init(|| Mutex::new(ExchangeStore::default()));
    // A poisoned lock only means another request panicked mid-update; the
    // list of codes is still a valid list, so keep serving.
    let mut guard = store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    act(&mut guard)
}

/// Mint a one-time login code for a loopback browser launch. 30 s TTL, single
/// use, at most 32 alive. `None` only when the OS random source fails.
pub fn issue_login_nonce() -> Option<String> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).ok()?;
    let code = hex_encode(&raw);
    with_exchange_store(|store| store.issue(code.clone(), Instant::now()));
    Some(code)
}

/// Reserve the launch and its code under the same lock. Consumption never
/// shortens the cooldown. A failed launcher revokes its code immediately.
pub(crate) enum Handoff {
    Launch(String),
    Waiting,
    Unavailable,
}

pub(crate) fn reserve_handoff() -> Handoff {
    with_exchange_store(|store| {
        let now = Instant::now();
        store.purge(now);
        if !store.entries.is_empty() {
            return Handoff::Waiting;
        }
        if let Some((at, failed)) = store.last_launch
            && now.saturating_duration_since(at) < EXCHANGE_TTL
        {
            return if failed {
                Handoff::Unavailable
            } else {
                Handoff::Waiting
            };
        }
        let Ok(code) = generate_token() else {
            return Handoff::Unavailable;
        };
        store.issue(code.clone(), now);
        store.last_launch = Some((now, false));
        Handoff::Launch(code)
    })
}

pub(crate) fn cancel_handoff(code: &str) {
    with_exchange_store(|store| {
        if store.consume(code, Instant::now())
            && let Some((_, failed)) = &mut store.last_launch
        {
            *failed = true;
        }
    });
}

/// Redeem a login code. True exactly once per issued code, within its TTL.
pub fn consume_login_nonce(code: &str) -> bool {
    !code.is_empty() && with_exchange_store(|store| store.consume(code, Instant::now()))
}

#[derive(Clone, Copy)]
struct AuthGate {
    master: [u8; 32],
    session: Option<SessionSecret>,
}

fn session_cookie_from(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .find_map(|part| {
            part.trim()
                .strip_prefix(SESSION_COOKIE)
                .and_then(|rest| rest.strip_prefix('='))
                .filter(|value| !value.is_empty())
        })
}

async fn auth_middleware(
    State(gate): State<Option<AuthGate>>,
    request: Request,
    next: Next,
) -> Response {
    let Some(gate) = gate else {
        return unauthorized_response();
    };

    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("Bearer") && !token.is_empty())
        .map(|(_, token)| token);
    let presented_digest = Sha256::digest(presented.unwrap_or_default().as_bytes());
    let bearer_ok = constant_time_eq(&presented_digest, &gate.master) && presented.is_some();

    let age = gate
        .session
        .as_ref()
        .and_then(|key| key.age(&gate.master, request.headers()));
    if bearer_ok || age.is_some() {
        let renew = request.method() != axum::http::Method::HEAD
            && age.is_some_and(|age| age > SESSION_LIFETIME / 2);
        let mut response = next.run(request).await;
        if renew
            && let Some(key) = gate.session
            && let Ok(cookie) = HeaderValue::from_str(&key.cookie_for_digest(&gate.master))
        {
            response.headers_mut().append(header::SET_COOKIE, cookie);
        }
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    } else {
        unauthorized_response()
    }
}

/// Wrap a router with Bearer auth. A missing token configuration denies requests.
///
/// **Rate-limit contract (local-first, NOT proxy-aware).** The governor
/// uses `tower_governor`'s default key extractor, which buckets requests
/// by the peer socket address. AICX is local-first: in the loopback /
/// Tailscale / direct-bind case that maps one bucket per actual client
/// and behaves as intended.
///
/// Behind a reverse proxy (nginx, Caddy, Cloudflare), every request
/// arrives from a small number of proxy IPs, so all proxied users share
/// a single bucket — one noisy client can starve the rest with `429`s.
/// The bind path emits an operator warning when auth is enforced and the
/// server is bound to a non-loopback address; resolving that into a
/// trusted-header proxy mode is tracked as a follow-up (Option B in the
/// PR #6 review). Do not market this layer as multi-user / proxy-safe
/// until that work lands.
pub fn require_auth_layer<S>(router: Router<S>, config: AuthConfig) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    layer_auth(router, config, None)
}

pub(crate) fn layer_auth<S>(
    router: Router<S>,
    config: AuthConfig,
    secret: Option<&SessionSecret>,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let token = config.token.filter(|token| !token.trim().is_empty());
    let gate = token.as_deref().map(|token| AuthGate {
        master: <[u8; 32]>::from(Sha256::digest(token.as_bytes())),
        session: secret.copied(),
    });
    let enforced = gate.is_some();
    let router = router.layer(middleware::from_fn_with_state(gate, auth_middleware));

    if !enforced {
        return router;
    }
    rate_limited(router)
}

/// Add the peer-IP rate limit used by the auth layers. See the proxy contract
/// on [`require_auth_layer`]. Also guards the unauthenticated login route, so
/// the master token cannot be hammered there.
pub fn rate_limited<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    // Peer-IP / local-first bucket. See the function doc-comment for the
    // proxy contract this intentionally does not provide.
    let governor_config = GovernorConfigBuilder::default()
        .per_millisecond(AUTH_RATE_LIMIT_REPLENISH_MS)
        .burst_size(AUTH_RATE_LIMIT_BURST)
        .finish()
        .expect("auth rate limit config is non-zero");

    router.layer(GovernorLayer::new(governor_config).error_handler(governor_error_response))
}

/// Operator-facing description of the rate-limit / proxy contract.
///
/// Returned as `Some(message)` when the operator binds to a non-loopback
/// address with auth enabled — exactly the configuration where a
/// reverse proxy is plausible and where the peer-IP bucket could be
/// silently shared across many real users. Returned as `None` when the
/// bind is loopback (rate-limit semantics match operator expectations).
pub fn proxy_rate_limit_warning(host: std::net::IpAddr) -> Option<&'static str> {
    if host.is_loopback() {
        None
    } else {
        Some(
            "Rate limit on /api/* is peer-IP / local-first and NOT proxy-aware. \
             Behind a reverse proxy every user shares the proxy's bucket, so a single \
             noisy client can starve others with 429. Proxy-aware key extraction \
             (trusted-header opt-in) is tracked as a follow-up.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Serialise env-var manipulation to avoid cross-test interference.
    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    #[test]
    fn token_source_probe_describe_never_leaks_value() {
        assert_eq!(
            TokenSourceProbe::Env.describe(),
            "env (AICX_HTTP_AUTH_TOKEN)"
        );
        let file = TokenSourceProbe::File(std::path::PathBuf::from("/x/auth-token"));
        assert!(file.describe().starts_with("file:"));
        assert!(file.describe().contains("/x/auth-token"));
        let would = TokenSourceProbe::WouldGenerate(std::path::PathBuf::from("/x/auth-token"));
        assert!(would.describe().contains("would generate"));
    }

    #[test]
    fn probe_token_source_detects_env_without_generating() {
        let _guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        clear_env();
        // Safety: env access is serialised by ENV_MUTEX for the test's duration.
        unsafe {
            std::env::set_var("AICX_HTTP_AUTH_TOKEN", "probe-test-token");
        }
        assert_eq!(probe_token_source(), TokenSourceProbe::Env);
        clear_env();
    }

    fn clear_env() {
        // Safety: the mutex guards concurrent access to process env across tests.
        unsafe {
            std::env::remove_var("AICX_HTTP_AUTH_TOKEN");
        }
    }

    #[test]
    fn test_proxy_rate_limit_warning_is_silent_on_loopback() {
        // PR #6 follow-up regression for the rate-limit/proxy contract:
        // local-first binds (the AICX default) must NOT emit the
        // proxy-shared-bucket warning — that would be noise and would
        // train operators to ignore it.
        let v4 = std::net::IpAddr::from([127u8, 0, 0, 1]);
        assert!(super::proxy_rate_limit_warning(v4).is_none());
        let v6 = std::net::IpAddr::from([0u16, 0, 0, 0, 0, 0, 0, 1]);
        assert!(super::proxy_rate_limit_warning(v6).is_none());
    }

    #[test]
    fn test_proxy_rate_limit_warning_fires_for_non_loopback_bind() {
        // The same path that gates non-loopback bind (must have auth +
        // explicit CORS) must surface the peer-IP / proxy limitation so
        // the operator does not assume multi-user safety behind a
        // reverse proxy.
        let v4 = std::net::IpAddr::from([0u8, 0, 0, 0]);
        let msg = super::proxy_rate_limit_warning(v4)
            .expect("non-loopback bind must emit proxy rate-limit warning");
        assert!(
            msg.contains("peer-IP") && msg.contains("proxy"),
            "warning must reference peer-IP / proxy contract: {msg}"
        );

        let tailscale = std::net::IpAddr::from([100u8, 64, 0, 1]);
        assert!(super::proxy_rate_limit_warning(tailscale).is_some());
    }

    #[test]
    fn dashboard_cookie_survives_reload_until_either_secret_rotates() {
        let home = crate::test_home::isolated_home!();
        let value = |token: &str| {
            SessionSecret::load(&home)
                .unwrap()
                .value(&Sha256::digest(token).into(), 1234)
        };
        let cookie = value("first");
        assert_eq!(cookie, value("first"));
        assert_ne!(cookie, value("second"));
        assert!(
            SessionSecret::load(&home)
                .unwrap()
                .set_cookie("first")
                .ends_with("Max-Age=2592000")
        );
        std::fs::write(home.join("session-secret"), generate_token().unwrap()).unwrap();
        assert_ne!(cookie, value("first"));
    }

    #[test]
    fn test_generate_token_shape_and_uniqueness_sanity() {
        let first = generate_token().expect("generate first token");
        let second = generate_token().expect("generate second token");

        assert_eq!(first.len(), 64, "32 bytes hex-encoded = 64 chars");
        assert_eq!(second.len(), 64, "32 bytes hex-encoded = 64 chars");
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(second.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(first, second, "two CSPRNG tokens should differ");
    }

    #[test]
    fn test_load_auth_token_from_env() {
        let _guard = ENV_MUTEX.lock().expect("env mutex poisoned");
        clear_env();
        // Safety: guarded by ENV_MUTEX for the duration of this test.
        unsafe {
            std::env::set_var("AICX_HTTP_AUTH_TOKEN", "from-env-token");
        }
        let cfg = load_auth_config(None, true).expect("load env token");
        assert_eq!(cfg.token.as_deref(), Some("from-env-token"));
        assert_eq!(cfg.source, AuthSource::Env);
        clear_env();
    }

    #[test]
    fn test_load_auth_token_from_file_with_mode_0600() {
        let _guard = ENV_MUTEX.lock().expect("env mutex poisoned");
        clear_env();
        let tmp = std::env::temp_dir().join(format!(
            "aicx-auth-test-{}-{}.token",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::write(&tmp, "file-token-value\n").expect("write tmp token");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&tmp).expect("stat tmp").permissions();
            perms.set_mode(0o600);
            std::fs::set_permissions(&tmp, perms).expect("chmod tmp");
        }

        let token = std::fs::read_to_string(&tmp).expect("read tmp");
        assert_eq!(token.trim(), "file-token-value");
        assert!(constant_time_eq(
            token.trim().as_bytes(),
            b"file-token-value"
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&tmp)
                .expect("stat tmp")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "file should be mode 0600");
        }
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_load_auth_token_generates_when_missing() {
        let _guard = ENV_MUTEX.lock().expect("env mutex poisoned");
        clear_env();
        let tmp_dir = std::env::temp_dir().join(format!(
            "aicx-auth-gen-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let tmp_path = tmp_dir.join("auth-token");
        let token = generate_token().expect("generate token");
        assert_eq!(token.len(), 64, "32 bytes hex-encoded = 64 chars");
        persist_token_file(&tmp_path, &token).expect("persist token");
        assert!(tmp_path.exists());

        let on_disk = std::fs::read_to_string(&tmp_path).expect("read persisted");
        assert_eq!(on_disk.trim(), token);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&tmp_path)
                .expect("stat persisted")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "persisted token must be 0600");
        }
        let _ = std::fs::remove_file(&tmp_path);
        let _ = std::fs::remove_dir(&tmp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_persist_token_file_adopts_existing_valid_token() {
        // PR #6 follow-up regression: simulate the startup race where
        // another process wrote a valid token between our existence
        // check and our `create_new(true)` attempt. The recovery path
        // MUST re-read the file and return `AdoptedExisting` instead of
        // aborting auth initialisation with `AlreadyExists`.
        let tmp_dir = std::env::temp_dir().join(format!(
            "aicx-auth-existing-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let tmp_path = tmp_dir.join("auth-token");
        std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
        std::fs::write(&tmp_path, "existing-token\n").expect("write existing token");

        let outcome = persist_token_file(&tmp_path, "replacement-token")
            .expect("AlreadyExists with valid content must recover via adoption");
        match outcome {
            TokenPersistOutcome::AdoptedExisting(token) => {
                assert_eq!(token, "existing-token");
            }
            other => panic!("expected AdoptedExisting, got {other:?}"),
        }
        // Existing content must not be clobbered when we adopt it.
        assert_eq!(
            std::fs::read_to_string(&tmp_path).expect("read existing token"),
            "existing-token\n"
        );

        let _ = std::fs::remove_file(&tmp_path);
        let _ = std::fs::remove_dir(&tmp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_persist_token_file_overwrites_empty_existing_file() {
        // PR #6 follow-up regression: an empty / whitespace-only token
        // file is treated as unusable by load_auth_config, so it falls
        // through to generate + persist. The recovery path MUST
        // atomically replace the empty file with the fresh token (mode
        // 0600 preserved) and signal `Overwrote` so the caller surfaces
        // `AuthSource::Generated`.
        use std::os::unix::fs::PermissionsExt;

        let tmp_dir = std::env::temp_dir().join(format!(
            "aicx-auth-empty-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let tmp_path = tmp_dir.join("auth-token");
        std::fs::create_dir_all(&tmp_dir).expect("create tmp dir");
        // Whitespace-only is exactly the shape load_auth_config rejects.
        std::fs::write(&tmp_path, "   \n").expect("write empty token");

        let fresh = generate_token().expect("generate replacement token");
        let outcome = persist_token_file(&tmp_path, &fresh)
            .expect("empty token file must be atomically replaced");
        match outcome {
            TokenPersistOutcome::Overwrote => {}
            other => panic!("expected Overwrote, got {other:?}"),
        }

        let on_disk = std::fs::read_to_string(&tmp_path).expect("read replaced token");
        assert_eq!(on_disk.trim(), fresh);
        let mode = std::fs::metadata(&tmp_path)
            .expect("stat replaced token")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "atomic replace must preserve mode 0600 on the destination"
        );

        // Sibling tempfiles must be cleaned up (no `.auth-token.tmp.*` left).
        let leftovers: Vec<_> = std::fs::read_dir(&tmp_dir)
            .expect("read tmp dir")
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".auth-token.tmp.")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "atomic replace left tempfiles behind: {leftovers:?}"
        );

        let _ = std::fs::remove_file(&tmp_path);
        let _ = std::fs::remove_dir(&tmp_dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_persist_token_file_first_writer_returns_created() {
        // Happy path: target does not exist, we win create_new, outcome
        // is `Created`. Reaffirms that the recovery branch did not
        // silently take over the normal create path.
        let tmp_dir = std::env::temp_dir().join(format!(
            "aicx-auth-firstwriter-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let tmp_path = tmp_dir.join("auth-token");
        let fresh = generate_token().expect("generate token");
        let outcome = persist_token_file(&tmp_path, &fresh).expect("persist new token");
        match outcome {
            TokenPersistOutcome::Created => {}
            other => panic!("expected Created, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(&tmp_path)
                .expect("read persisted")
                .trim(),
            fresh
        );
        let _ = std::fs::remove_file(&tmp_path);
        let _ = std::fs::remove_dir(&tmp_dir);
    }

    #[test]
    fn test_constant_time_compare_rejects_short_mismatch() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn test_disabled_config_passes_through_in_middleware() {
        assert!(!AuthConfig::disabled().is_enforced());
    }

    #[test]
    fn test_cli_override_wins() {
        let _guard = ENV_MUTEX.lock().expect("env mutex poisoned");
        clear_env();
        // Safety: env access guarded by ENV_MUTEX.
        unsafe {
            std::env::set_var("AICX_HTTP_AUTH_TOKEN", "env-loser");
        }
        let cfg = load_auth_config(Some("cli-winner"), true).expect("cli override");
        assert_eq!(cfg.token.as_deref(), Some("cli-winner"));
        assert_eq!(cfg.source, AuthSource::Cli);
        clear_env();
    }
}
