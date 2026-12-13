//! Operational MCP call diagnostics. The writer accepts only a closed record.

use serde::Serialize;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(crate) const CORRELATION_HEADER: &str = "x-aicx-correlation-id";
pub(crate) const CORRELATION_KEY: &str = "correlation_id";
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;
const BACKUPS: usize = 4;
static REPORTED_WRITE_FAILURE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Serialize)]
#[serde(transparent)]
pub(crate) struct McpCorrelationId(String);

impl McpCorrelationId {
    pub(crate) fn mint() -> Result<Self, getrandom::Error> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)?;
        Ok(Self(hex::encode(bytes)))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AuditTransport {
    Http,
    Stdio,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AuditTool {
    AicxSearch,
    AicxRead,
    AicxRank,
    AicxSteer,
    AicxIntents,
    AicxIndexStatus,
    AicxSessions,
    AicxSession,
    AicxContinuity,
    UnknownTool,
}

impl AuditTool {
    pub(crate) fn from_route(name: Option<&str>) -> Self {
        match name {
            Some("aicx_search") => Self::AicxSearch,
            Some("aicx_read") => Self::AicxRead,
            Some("aicx_rank") => Self::AicxRank,
            Some("aicx_steer") => Self::AicxSteer,
            Some("aicx_intents") => Self::AicxIntents,
            Some("aicx_index_status") => Self::AicxIndexStatus,
            Some("aicx_sessions") => Self::AicxSessions,
            Some("aicx_session") => Self::AicxSession,
            Some("aicx_continuity") => Self::AicxContinuity,
            _ => Self::UnknownTool,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AuditError {
    UnsupportedProtocolVersion,
    MissingRequiredClientCapability,
    HeaderMismatch,
    ResourceNotFound,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    InternalError,
    ParseError,
    ToolError,
    OtherRpcError,
}

impl From<rmcp::model::ErrorCode> for AuditError {
    fn from(code: rmcp::model::ErrorCode) -> Self {
        use rmcp::model::ErrorCode;
        match code {
            ErrorCode::UNSUPPORTED_PROTOCOL_VERSION => Self::UnsupportedProtocolVersion,
            ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY => Self::MissingRequiredClientCapability,
            ErrorCode::HEADER_MISMATCH => Self::HeaderMismatch,
            ErrorCode::RESOURCE_NOT_FOUND => Self::ResourceNotFound,
            ErrorCode::INVALID_REQUEST => Self::InvalidRequest,
            ErrorCode::METHOD_NOT_FOUND => Self::MethodNotFound,
            ErrorCode::INVALID_PARAMS => Self::InvalidParams,
            ErrorCode::INTERNAL_ERROR => Self::InternalError,
            ErrorCode::PARSE_ERROR => Self::ParseError,
            _ => Self::OtherRpcError,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IncompleteReason {
    Page,
    Truncated,
    SemanticFallback,
    FilterPartial,
    SourceErrors,
    Warnings,
    PrefixChanged,
    PrivacyPolicyNewerThanIndex,
    Coverage,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum AuditStatus {
    Ok,
    Partial,
    Error,
}

#[derive(Serialize)]
pub(crate) struct AuditRecord {
    schema: &'static str,
    ts: String,
    correlation_id: McpCorrelationId,
    transport: AuditTransport,
    tool_name: AuditTool,
    duration_ms: u64,
    status: AuditStatus,
    error_code: Option<AuditError>,
    response_bytes: usize,
    incomplete: bool,
    incomplete_reasons: Vec<IncompleteReason>,
}

impl AuditRecord {
    pub(crate) fn new(
        correlation_id: McpCorrelationId,
        transport: AuditTransport,
        tool_name: AuditTool,
        duration: Duration,
        error_code: Option<AuditError>,
        response_bytes: usize,
        incomplete_reasons: Vec<IncompleteReason>,
    ) -> Self {
        let incomplete = !incomplete_reasons.is_empty();
        let status = if error_code.is_some() {
            AuditStatus::Error
        } else if incomplete {
            AuditStatus::Partial
        } else {
            AuditStatus::Ok
        };
        Self {
            schema: "aicx.mcp_audit.v1",
            ts: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            correlation_id,
            transport,
            tool_name,
            duration_ms: duration.as_millis().min(u128::from(u64::MAX)) as u64,
            status,
            error_code,
            response_bytes,
            incomplete,
            incomplete_reasons,
        }
    }
}

pub(crate) struct McpAuditLog {
    path: PathBuf,
    default_location: bool,
}

impl McpAuditLog {
    pub(crate) fn from_home(home: &Path) -> Option<Self> {
        match std::env::var_os("AICX_MCP_AUDIT_LOG") {
            Some(value) if value == "off" => None,
            Some(value) if !value.is_empty() => Some(Self {
                path: PathBuf::from(value),
                default_location: false,
            }),
            _ => Some(Self {
                path: home.join("state/mcp-audit.jsonl"),
                default_location: true,
            }),
        }
    }

    pub(crate) fn write(&self, record: &AuditRecord) {
        if self.append(record).is_err() && !REPORTED_WRITE_FAILURE.swap(true, Ordering::Relaxed) {
            // Avoid repeating a write error or exposing a configured path.
            let _ = writeln!(
                io::stderr().lock(),
                "ERROR mcp.audit: unable to write MCP audit log"
            );
        }
    }

    fn append(&self, record: &AuditRecord) -> io::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        let parent = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        ensure_private_directory(parent, self.default_location)?;

        // This stable sibling survives rotation. Lock before opening or
        // renaming the active inode so separate server processes serialize too.
        let lock = open_private(&with_suffix(&self.path, ".lock"), false)?;
        lock.lock()?;
        let mut log = open_private(&self.path, true)?;
        let mut previous_len = log.metadata()?.len();
        if previous_len.saturating_add(line.len() as u64) > MAX_LOG_BYTES {
            drop(log);
            rotate(&self.path)?;
            log = open_private(&self.path, true)?;
            previous_len = 0;
        }
        let written = log.write_all(&line).and_then(|()| log.flush());
        if written.is_err() {
            let _ = log.set_len(previous_len);
        }
        written
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

fn rotate(path: &Path) -> io::Result<()> {
    for number in (1..BACKUPS).rev() {
        let previous = with_suffix(path, &format!(".{number}"));
        let next = with_suffix(path, &format!(".{}", number + 1));
        match fs::rename(previous, next) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    fs::rename(path, with_suffix(path, ".1"))
}

fn ensure_private_directory(path: &Path, default_location: bool) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Err(io::Error::other(
            "audit directory is not a regular directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if default_location {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        } else if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "audit directory is accessible to other users",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = default_location;
    Ok(())
}

fn open_private(path: &Path, append: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).append(append);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    if let Ok(metadata) = fs::symlink_metadata(path)
        && !metadata.is_file()
    {
        return Err(io::Error::other("audit entry is not a regular file"));
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("audit entry is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_rotates_to_four_backups() {
        let home = std::env::temp_dir().join(format!(
            "aicx-audit-rotation-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let path = home.join("state/mcp-audit.jsonl");
        ensure_private_directory(path.parent().unwrap(), true).unwrap();
        let log = McpAuditLog {
            path: path.clone(),
            default_location: true,
        };
        let record = AuditRecord::new(
            McpCorrelationId::mint().unwrap(),
            AuditTransport::Stdio,
            AuditTool::AicxRead,
            Duration::ZERO,
            None,
            1,
            Vec::new(),
        );
        for _ in 0..5 {
            open_private(&path, true)
                .unwrap()
                .set_len(MAX_LOG_BYTES)
                .unwrap();
            log.append(&record).unwrap();
        }
        let line = fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["transport"], "stdio");
        for number in 1..=4 {
            assert_eq!(
                fs::metadata(with_suffix(&path, &format!(".{number}")))
                    .unwrap()
                    .len(),
                MAX_LOG_BYTES
            );
        }
        assert!(!with_suffix(&path, ".5").exists());
        fs::remove_dir_all(&home).unwrap();
    }
}
