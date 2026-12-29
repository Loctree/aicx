//! Deterministic locate-before-parse catalog for physical agent sessions.
//!
//! The catalog deliberately stops at bounded identity headers. It never parses
//! conversation bodies and never lets directory traversal order choose a
//! winner. A physical filename UUID is the stable source identity; when there
//! is no filename UUID, the first valid root-record id owns the source. Later
//! root ids are aliases, while explicitly scoped child/subagent ids remain
//! children and cannot replace the source identity.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use aicx_parser::sanitize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Maximum physical bytes read from one candidate while cataloging identity.
pub const MAX_HEADER_BYTES: usize = 256 * 1024;
/// Maximum JSON/JSONL records inspected from one candidate.
pub const MAX_HEADER_LINES: usize = 128;
/// Maximum bytes retained from any individual header record.
pub const MAX_HEADER_LINE_BYTES: usize = 64 * 1024;
const MAX_SCAN_DEPTH: usize = 12;
const MAX_ID_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentKind {
    Claude,
    Codex,
    Gemini,
    Junie,
    Grok,
    Kimi,
    Cursor,
    Copilot,
    Omp,
    Agy,
}

impl AgentKind {
    pub const ALL: [Self; 10] = [
        Self::Claude,
        Self::Codex,
        Self::Gemini,
        Self::Junie,
        Self::Grok,
        Self::Kimi,
        Self::Cursor,
        Self::Copilot,
        Self::Omp,
        Self::Agy,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Junie => "junie",
            Self::Grok => "grok",
            Self::Kimi => "kimi",
            Self::Cursor => "cursor",
            Self::Copilot => "copilot",
            Self::Omp => "omp",
            Self::Agy => "agy",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "gemini" | "gemini-antigravity" => Some(Self::Gemini),
            "agy" | "antigravity" | "antigravity-cli" => Some(Self::Agy),
            "junie" => Some(Self::Junie),
            "grok" => Some(Self::Grok),
            "kimi" => Some(Self::Kimi),
            "cursor" | "cursor-agent" => Some(Self::Cursor),
            "copilot" | "copilot-cli" | "github-copilot" | "github-copilot-cli" => {
                Some(Self::Copilot)
            }
            "omp" | "pi" | "oh-my-pi" => Some(Self::Omp),
            _ => None,
        }
    }

    /// On-disk session root for this agent under the operator home.
    pub fn session_root(self, home: &Path) -> PathBuf {
        match self {
            Self::Claude => home.join(".claude").join("projects"),
            Self::Codex => home.join(".codex").join("sessions"),
            Self::Gemini => home.join(".gemini").join("tmp"),
            Self::Grok => home.join(".grok").join("sessions"),
            Self::Junie => home.join(".junie").join("sessions"),
            Self::Kimi => home.join(".kimi-code").join("sessions"),
            Self::Cursor => home.join(".cursor").join("projects"),
            Self::Copilot => copilot_session_root(home),
            Self::Omp => omp_session_root(home),
            Self::Agy => agy_session_root(home),
        }
    }

    /// Every on-disk root this agent may write. Omp and upstream pi share one
    /// catalog identity and two stores. Agy reads the CLI store and the IDE store.
    pub fn session_roots(self, home: &Path) -> Vec<PathBuf> {
        match self {
            Self::Codex => vec![
                self.session_root(home),
                home.join(".codex/archived_sessions"),
            ],
            Self::Omp => omp_session_roots(home),
            Self::Agy => agy_session_roots(home),
            other => vec![other.session_root(home)],
        }
    }

    pub const fn parser_kind(self) -> aicx_parser::engine::AgentKind {
        match self {
            Self::Claude => aicx_parser::engine::AgentKind::Claude,
            Self::Codex => aicx_parser::engine::AgentKind::Codex,
            Self::Gemini => aicx_parser::engine::AgentKind::Gemini,
            Self::Grok => aicx_parser::engine::AgentKind::Grok,
            Self::Junie => aicx_parser::engine::AgentKind::Junie,
            Self::Kimi => aicx_parser::engine::AgentKind::Kimi,
            Self::Cursor => aicx_parser::engine::AgentKind::Cursor,
            Self::Copilot => aicx_parser::engine::AgentKind::Copilot,
            Self::Omp => aicx_parser::engine::AgentKind::Omp,
            Self::Agy => aicx_parser::engine::AgentKind::Agy,
        }
    }

    fn accepts_extension(self, extension: Option<&str>) -> bool {
        match self {
            Self::Gemini => matches!(extension, Some("json" | "jsonl")),
            Self::Agy => extension == Some("db"),
            Self::Claude
            | Self::Codex
            | Self::Junie
            | Self::Grok
            | Self::Kimi
            | Self::Cursor
            | Self::Copilot
            | Self::Omp => extension == Some("jsonl"),
        }
    }

    /// Grok session dirs carry multiple JSONL streams (chat, events, updates,
    /// hunks, rewind). Only `chat_history.jsonl` is conversation content;
    /// telemetry streams must not become catalog identity.
    ///
    /// Gemini CLI keeps a conversation only under `<project>/chats/`: either
    /// `chats/session-*.json[l]` or, for resumed sessions, `chats/<uuid>/<id>.json`.
    /// The same project directory also holds `logs.json`, `checkpoint-*.json`,
    /// `.extraction-state.json` and `formatted_context.json`, which are JSON but
    /// are not sessions. Filter by path before invoking the adapter.
    ///
    /// Kimi session dirs hold one `wire.jsonl` per agent lane
    /// (`session_<uuid>/agents/<agentId>/wire.jsonl`) plus non-conversation
    /// material (`state.json`, `logs/`, `tasks/`, `file-history/`). Only the
    /// per-lane wire file is a session source.
    ///
    /// Cursor project dirs hold the conversation only under
    /// `agent-transcripts/<uuid>/<uuid>.jsonl`; siblings (`agent-tools/`,
    /// `terminals/`, `repo.json`, `worker.log`) are never a session. The
    /// shape check keeps any future non-transcript `.jsonl` from becoming
    /// catalog identity.
    fn is_primary_source_file(self, path: &Path) -> bool {
        match self {
            Self::Grok => {
                path.file_name().and_then(|name| name.to_str()) == Some("chat_history.jsonl")
            }
            Self::Cursor => {
                let stem_owns_session_dir = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .zip(
                        path.parent()
                            .and_then(|dir| dir.file_name())
                            .and_then(|name| name.to_str()),
                    )
                    .is_some_and(|(stem, dir)| stem == dir && is_uuid(stem));
                stem_owns_session_dir
                    && path
                        .ancestors()
                        .nth(2)
                        .and_then(|dir| dir.file_name())
                        .and_then(|name| name.to_str())
                        == Some("agent-transcripts")
            }
            Self::Gemini => path
                .ancestors()
                .skip(1)
                .take(2)
                .any(|dir| dir.file_name().and_then(|name| name.to_str()) == Some("chats")),
            Self::Kimi => path.file_name().and_then(|name| name.to_str()) == Some("wire.jsonl"),
            Self::Copilot => is_copilot_source_file(path),
            // `<encoded-cwd>/<ISO-ts>_<uuid>.jsonl` directly under the sessions
            // root. Nested tool logs live one directory deeper and are not
            // sessions, the same way Cursor `agent-tools/` is not a transcript.
            Self::Omp => is_omp_source_file(path),
            Self::Agy => is_agy_source_file(path),
            Self::Claude | Self::Codex | Self::Junie => true,
        }
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceFingerprint {
    pub len: u64,
    pub modified_unix_nanos: u128,
    /// Cheap physical identity on Unix (dev/inode/ctime/mode/owner); on
    /// platforms without that proof this includes a streaming content digest.
    pub physical_identity: Vec<u64>,
    /// Separate artifact evidence for multi-file sources. Size and freshness
    /// retain their physical meanings; neither encodes this digest.
    pub bundle_fingerprint: Option<String>,
}

impl SourceFingerprint {
    fn from_path(path: &Path, metadata: &fs::Metadata) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            let _ = path;
            Ok(Self::from_metadata(metadata))
        }
        #[cfg(not(unix))]
        {
            let mut file = sanitize::open_file_validated(path).map_err(std::io::Error::other)?;
            Self::from_open_file(&mut file, metadata)
        }
    }

    /// Fingerprint an already-open file. The descriptor must be the no-follow
    /// open of the catalog entry; callers must not substitute a path open,
    /// which would follow a symlink or junction that replaced the directory.
    fn from_open_file(file: &mut std::fs::File, metadata: &fs::Metadata) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            let _ = file;
            Ok(Self::from_metadata(metadata))
        }
        #[cfg(not(unix))]
        {
            let mut hasher = Sha256::new();
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hasher.update(&buffer[..count]);
            }
            let physical_identity = hasher
                .finalize()
                .chunks_exact(8)
                .map(|bytes| u64::from_le_bytes(bytes.try_into().expect("eight-byte digest chunk")))
                .collect();
            Ok(Self {
                len: metadata.len(),
                modified_unix_nanos: modified_unix_nanos(metadata),
                physical_identity,
                bundle_fingerprint: None,
            })
        }
    }

    /// Whether `now` is the same single file with more bytes. Size alone cannot
    /// show that the first bytes are untouched, so use this only for logs that
    /// are appended to. Always false where the platform has no file identity.
    #[cfg_attr(not(all(unix, feature = "app")), allow(dead_code))]
    pub(crate) fn grew_into(&self, now: &Self) -> bool {
        // dev, inode, mode, uid, gid. The change time moves with every append.
        #[cfg(unix)]
        let same_file = match (&self.physical_identity[..], &now.physical_identity[..]) {
            ([dev, ino, _, _, access @ ..], [now_dev, now_ino, _, _, now_access @ ..]) => {
                (dev, ino, access) == (now_dev, now_ino, now_access)
            }
            _ => false,
        };
        #[cfg(not(unix))]
        let same_file = false;
        same_file
            && self.bundle_fingerprint.is_none()
            && now.bundle_fingerprint.is_none()
            && now.len > self.len
    }

    #[cfg(unix)]
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            len: metadata.len(),
            modified_unix_nanos: modified_unix_nanos(metadata),
            physical_identity: vec![
                metadata.dev(),
                metadata.ino(),
                metadata.ctime() as u64,
                metadata.ctime_nsec() as u64,
                metadata.mode() as u64,
                metadata.uid() as u64,
                metadata.gid() as u64,
            ],
            bundle_fingerprint: None,
        }
    }
}

fn modified_unix_nanos(metadata: &fs::Metadata) -> u128 {
    metadata
        .modified()
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// GitHub Copilot CLI and SDK honor COPILOT_HOME for their configuration and
/// persisted sessions. Storage.home/AICX_HOME do not move provider sources.
pub fn copilot_session_root(home: &Path) -> PathBuf {
    let configured = std::env::var_os("COPILOT_HOME");
    copilot_session_root_from(home, configured.as_deref())
}

fn copilot_session_root_from(home: &Path, configured: Option<&std::ffi::OsStr>) -> PathBuf {
    configured
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".copilot"))
        .join("session-state")
}

/// Copilot stores one conversation at `session-state/<id>/events.jsonl`.
/// Global usage events and JSONL inside checkpoints/tool artifacts are not
/// conversation sources, even when they reuse the same filename.
pub(crate) fn is_copilot_source_file(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some("events.jsonl")
        && path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(is_copilot_source_id)
        && path
            .ancestors()
            .nth(2)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            == Some("session-state")
}

fn is_copilot_source_id(value: &str) -> bool {
    !value.starts_with('.')
        && !value.contains(':')
        && validate_identity(value).is_some_and(|id| id == value)
}

/// oh-my-pi sessions. Upstream pi uses the same layout under `~/.pi`.
pub fn omp_session_root(home: &Path) -> PathBuf {
    home.join(".omp").join("agent").join("sessions")
}

pub fn pi_session_root(home: &Path) -> PathBuf {
    home.join(".pi").join("agent").join("sessions")
}

pub fn omp_session_roots(home: &Path) -> Vec<PathBuf> {
    vec![omp_session_root(home), pi_session_root(home)]
}

/// Antigravity CLI conversations. The IDE store is the second root.
pub fn agy_session_root(home: &Path) -> PathBuf {
    home.join(".gemini")
        .join("antigravity-cli")
        .join("conversations")
}

pub fn agy_ide_session_root(home: &Path) -> PathBuf {
    home.join(".gemini")
        .join("antigravity")
        .join("conversations")
}

pub fn agy_session_roots(home: &Path) -> Vec<PathBuf> {
    vec![agy_session_root(home), agy_ide_session_root(home)]
}

/// A native agy conversation is `<cascade-uuid>.db` directly under
/// `antigravity-cli/conversations` or `antigravity/conversations`.
/// `.pb` exports, WAL sidecars, and non-UUID names are not sessions.
pub(crate) fn is_agy_source_file(path: &Path) -> bool {
    let stem = path.file_stem().and_then(|stem| stem.to_str());
    path.extension().and_then(|ext| ext.to_str()) == Some("db")
        && stem.is_some_and(|stem| is_uuid(stem) && uuid_from_filename(stem).is_some())
        && ancestor_name(path, 1) == Some("conversations")
        && matches!(
            ancestor_name(path, 2),
            Some("antigravity-cli" | "antigravity")
        )
}

/// A real omp/pi session is a JSONL whose stem ends in a UUID and whose
/// ancestors are `<store>/.{omp,pi}/agent/sessions/<encoded-cwd>/<file>`.
/// Tool-log JSONL nested inside `<ISO-ts>_<uuid>/` fails the `sessions`
/// ancestor check.
pub(crate) fn is_omp_source_file(path: &Path) -> bool {
    let stem = path.file_stem().and_then(|stem| stem.to_str());
    path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
        && stem.is_some_and(|stem| uuid_from_filename(stem).is_some())
        && ancestor_name(path, 2) == Some("sessions")
        && ancestor_name(path, 3) == Some("agent")
        && matches!(ancestor_name(path, 4), Some(".omp" | ".pi"))
}

fn ancestor_name(path: &Path, nth: usize) -> Option<&str> {
    path.ancestors()
        .nth(nth)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
}

/// Metadata fingerprint of the finite source bundle. Copilot's optional
/// workspace sidecar participates because an unchanged event stream can gain
/// a repository association or title when that sidecar changes.
#[cfg_attr(not(feature = "app"), allow(dead_code))]
pub(crate) fn source_bundle_fingerprint(path: &Path) -> std::io::Result<SourceFingerprint> {
    let mut fingerprint = SourceFingerprint::from_path(path, &fs::metadata(path)?)?;
    fingerprint_sidecars(path, None, &mut fingerprint)?;
    Ok(fingerprint)
}

/// Fingerprint `name` through `dir`, which is the no-follow handle that listed
/// it. A symlink or junction that replaced `dir`'s path is not followed.
fn source_bundle_fingerprint_at(
    dir: &std::fs::File,
    name: &std::ffi::OsStr,
    path: &Path,
) -> std::io::Result<SourceFingerprint> {
    let mut file = open_file_nofollow(dir, name)?;
    let metadata = file.metadata()?;
    let mut fingerprint = SourceFingerprint::from_open_file(&mut file, &metadata)?;
    fingerprint_sidecars(path, Some(dir), &mut fingerprint)?;
    Ok(fingerprint)
}

fn fingerprint_sidecars(
    path: &Path,
    dir: Option<&std::fs::File>,
    fingerprint: &mut SourceFingerprint,
) -> std::io::Result<()> {
    if is_copilot_source_file(path) {
        let mut bundle = Sha256::new();
        bundle.update(b"copilot-source-bundle.v1\0events.jsonl\0");
        bundle.update(fingerprint.len.to_le_bytes());
        bundle.update(fingerprint.modified_unix_nanos.to_le_bytes());
        bundle.update(b"workspace.yaml\0");
        if let Some(companion) = copilot_sidecar_fingerprint(path, dir)? {
            bundle.update(b"present\0");
            bundle.update(companion.0.len.to_le_bytes());
            bundle.update(companion.0.modified_unix_nanos.to_le_bytes());
            bundle.update(&companion.1);
            fingerprint.len = fingerprint.len.saturating_add(companion.0.len);
            fingerprint.modified_unix_nanos = fingerprint
                .modified_unix_nanos
                .max(companion.0.modified_unix_nanos);
        } else {
            bundle.update(b"absent\0");
        }
        fingerprint.bundle_fingerprint = Some(hex::encode(bundle.finalize()));
    } else if is_agy_source_file(path) {
        // WAL appends move `.db-wal` while `.db` mtime stays put. Stat only:
        // opening the database would refresh `.db-shm` and is not a catalog probe.
        let mut bundle = Sha256::new();
        bundle.update(b"agy-source-bundle.v1\0db\0");
        bundle.update(fingerprint.len.to_le_bytes());
        bundle.update(fingerprint.modified_unix_nanos.to_le_bytes());
        bundle.update(b"db-wal\0");
        if let Some(metadata) = agy_wal_metadata(path, dir) {
            let modified = modified_unix_nanos(&metadata);
            bundle.update(b"present\0");
            bundle.update(metadata.len().to_le_bytes());
            bundle.update(modified.to_le_bytes());
            fingerprint.modified_unix_nanos = fingerprint.modified_unix_nanos.max(modified);
        } else {
            bundle.update(b"absent\0");
        }
        fingerprint.bundle_fingerprint = Some(hex::encode(bundle.finalize()));
    }
    Ok(())
}

/// `(fingerprint, bundle-suffix bytes)`. `None` means the sidecar is absent.
/// A symlink sidecar is absent: the directory handle is not followed.
fn copilot_sidecar_fingerprint(
    path: &Path,
    dir: Option<&std::fs::File>,
) -> std::io::Result<Option<(SourceFingerprint, Vec<u8>)>> {
    let companion = if let Some(dir) = dir {
        let mut sidecar = match open_file_nofollow(dir, std::ffi::OsStr::new("workspace.yaml")) {
            Ok(sidecar) => sidecar,
            Err(_) => return Ok(None),
        };
        let metadata = sidecar.metadata()?;
        if !metadata.is_file() {
            return Ok(None);
        }
        SourceFingerprint::from_open_file(&mut sidecar, &metadata)?
    } else {
        let Some(sidecar) = path.parent().map(|parent| parent.join("workspace.yaml")) else {
            return Ok(None);
        };
        let Ok(metadata) = fs::symlink_metadata(&sidecar) else {
            return Ok(None);
        };
        if !metadata.is_file() {
            return Ok(None);
        }
        SourceFingerprint::from_path(&sidecar, &metadata)?
    };
    // Native workspace metadata is small. Hash its bytes inside the same
    // bounded metadata budget, catching preserved-mtime edits too; oversized
    // sidecars still retain independent size+mtime.
    let mut suffix = Vec::new();
    if companion.len <= MAX_HEADER_BYTES as u64 {
        let mut bytes = Vec::new();
        let read = if let Some(dir) = dir {
            let sidecar = open_file_nofollow(dir, std::ffi::OsStr::new("workspace.yaml"))?;
            sidecar
                .take(MAX_HEADER_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        } else {
            let sidecar = path.parent().unwrap().join("workspace.yaml");
            let file = sanitize::open_file_validated(&sidecar).map_err(std::io::Error::other)?;
            file.take(MAX_HEADER_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        };
        read?;
        suffix.extend_from_slice(b"content\0");
        suffix.extend_from_slice(&Sha256::digest(&bytes));
    } else {
        suffix.extend_from_slice(b"oversized-metadata\0");
    }
    Ok(Some((companion, suffix)))
}

fn agy_wal_metadata(path: &Path, dir: Option<&std::fs::File>) -> Option<fs::Metadata> {
    let wal_name = path.with_extension("db-wal").file_name()?.to_os_string();
    if let Some(dir) = dir {
        let file = open_file_nofollow(dir, &wal_name).ok()?;
        let metadata = file.metadata().ok()?;
        metadata.is_file().then_some(metadata)
    } else {
        let metadata = fs::symlink_metadata(path.with_extension("db-wal")).ok()?;
        metadata.is_file().then_some(metadata)
    }
}

#[derive(Debug, Default)]
pub(crate) struct CopilotMetadata {
    pub cwd: Option<String>,
    pub repository: Option<String>,
    pub title: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

/// Bounded metadata probe, with the event header taking precedence over the
/// optional YAML sidecar. A malformed sidecar never hides valid events.
pub(crate) fn copilot_metadata(path: &Path) -> CopilotMetadata {
    let mut metadata = CopilotMetadata::default();
    if let Ok(file) = sanitize::open_file_validated(path) {
        let mut reader = BufReader::new(file.take(MAX_HEADER_BYTES as u64));
        for _ in 0..MAX_HEADER_LINES {
            let Ok(Some(line)) = sanitize::read_line_capped(&mut reader, MAX_HEADER_LINE_BYTES)
            else {
                break;
            };
            if line.exceeded {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line.line.trim()) else {
                continue;
            };
            let event_type = value.get("type").and_then(Value::as_str);
            if !matches!(event_type, Some("session.start" | "session.resume")) {
                continue;
            }
            let data = &value["data"];
            if let Some(cwd) = nonempty_string(&data["context"]["cwd"])
                .or_else(|| nonempty_string(&data["context"]["gitRoot"]))
            {
                metadata.cwd = Some(cwd);
            }
            if let Some(repository) = nonempty_string(&data["context"]["repository"]) {
                metadata.repository = Some(repository);
            }
            if event_type == Some("session.start") && metadata.created_at.is_none() {
                metadata.created_at = nonempty_string(&data["startTime"])
                    .or_else(|| nonempty_string(&value["timestamp"]));
            }
            if event_type == Some("session.resume") {
                metadata.updated_at = nonempty_string(&value["timestamp"]);
            }
        }
    }
    if let Some(sidecar) = path.parent().map(|parent| parent.join("workspace.yaml"))
        && fs::symlink_metadata(&sidecar).is_ok_and(|metadata| metadata.is_file())
        && let Ok(file) = sanitize::open_file_validated(&sidecar)
    {
        let mut bytes = Vec::new();
        if file
            .take(MAX_HEADER_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_ok()
            && bytes.len() <= MAX_HEADER_BYTES
            && let Ok(value) = serde_yaml::from_slice::<Value>(&bytes)
        {
            metadata.cwd = metadata.cwd.or_else(|| {
                nonempty_string(&value["cwd"]).or_else(|| nonempty_string(&value["git_root"]))
            });
            metadata.repository = metadata
                .repository
                .or_else(|| nonempty_string(&value["repository"]));
            metadata.title = nonempty_string(&value["name"]);
            metadata.created_at = metadata
                .created_at
                .or_else(|| nonempty_string(&value["created_at"]));
            metadata.updated_at = nonempty_string(&value["updated_at"]).or(metadata.updated_at);
        }
    }
    metadata
}

fn nonempty_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScopedChildIdentity {
    pub id: String,
    pub parent_id: Option<String>,
}

/// Result of [`SessionCatalog::scan_hot_window`]: walk-only totals plus fully
/// probed sources for the fresh (in-window) candidates only.
#[derive(Debug, Clone)]
pub struct HotWindowScan {
    pub total_candidates: usize,
    pub newest_modified_unix_nanos: Option<u128>,
    pub fresh_sources: Vec<CatalogSource>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSource {
    pub agent: AgentKind,
    /// Stable identity of the physical source, independent of logical drift.
    pub source_id: String,
    /// First valid top-level record id, if the source asserted one.
    pub logical_session_id: Option<String>,
    /// Ordered later top-level ids observed within the bounded header.
    pub aliases: Vec<String>,
    /// Validated aliases derived from the physical filename.
    pub filename_aliases: Vec<String>,
    /// Child identities never promoted into source/logical identity.
    pub scoped_children: Vec<ScopedChildIdentity>,
    pub path: PathBuf,
    /// True when no valid logical root id exists and identity came from source
    /// coordinates (UUID/filename) only.
    pub identity_inferred: bool,
    pub fingerprint: SourceFingerprint,
    pub header_truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    ExactSourceId,
    ExactLogicalId,
    ExactAlias,
    ExactFilenameAlias,
    UuidSuffix,
    UniquePrefix,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSource {
    pub query: String,
    pub matched_by: MatchKind,
    pub source: CatalogSource,
    /// Loud identity drift receipt for every non-canonical resolver match.
    /// Consumers must render this or refuse; silently discarding it recreates
    /// the alias-substitution bug this catalog exists to prevent.
    pub substitution_notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CatalogCandidateSummary {
    pub source_id: String,
    pub logical_session_id: Option<String>,
    pub path: PathBuf,
    pub identity_inferred: bool,
}

impl From<&CatalogSource> for CatalogCandidateSummary {
    fn from(source: &CatalogSource) -> Self {
        Self {
            source_id: source.source_id.clone(),
            logical_session_id: source.logical_session_id.clone(),
            path: source.path.clone(),
            identity_inferred: source.identity_inferred,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogError {
    InvalidQuery(String),
    Io {
        path: PathBuf,
        message: String,
    },
    Missing {
        query: String,
        agent: AgentKind,
        candidates_scanned: usize,
    },
    Ambiguous {
        query: String,
        candidates: Vec<CatalogCandidateSummary>,
    },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidQuery(query) => write!(formatter, "invalid session reference `{query}`"),
            Self::Io { path, message } => {
                write!(
                    formatter,
                    "session catalog I/O error at {}: {message}",
                    path.display()
                )
            }
            Self::Missing {
                query,
                agent,
                candidates_scanned,
            } => write!(
                formatter,
                "no {agent} session matched `{query}` ({candidates_scanned} candidate source(s))"
            ),
            Self::Ambiguous { query, candidates } => {
                write!(formatter, "session reference `{query}` is ambiguous:")?;
                for candidate in candidates {
                    write!(
                        formatter,
                        "\n- {} ({})",
                        candidate.source_id,
                        candidate.path.display()
                    )?;
                }
                Ok(())
            }
        }
    }
}

/// Concise macOS TCC remediation hint when walking or reading a provider root fails with EPERM/EACCES.
pub fn macos_tcc_remediation_hint(path: &Path) -> String {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "aicx".to_string());
    let scope = if path.starts_with("/Volumes") {
        "Removable Volumes or Full Disk Access"
    } else {
        "Full Disk Access (or Removable Volumes if on an external disk)"
    };
    format!(
        "macOS TCC hint: grant {scope} to `{exe}` in System Settings -> Privacy & Security, or move `[sources].root` to a readable location"
    )
}

/// True when a formatted I/O error message indicates EPERM/EACCES / PermissionDenied.
pub fn is_permission_denied_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("permission denied")
        || lower.contains("operation not permitted")
        || lower.contains("access is denied")
        || (cfg!(unix) && (lower.contains("(os error 1)") || lower.contains("(os error 13)")))
        || (cfg!(windows) && lower.contains("(os error 5)"))
}

fn is_permission_denied_anyhow(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
    }) || is_permission_denied_message(&format!("{error:#}"))
}

fn catalog_io_error(path: PathBuf, error: anyhow::Error) -> CatalogError {
    let raw = error.to_string();
    let message = if is_permission_denied_anyhow(&error) && !raw.contains("Full Disk Access") {
        format!("{raw}; {}", macos_tcc_remediation_hint(&path))
    } else {
        raw
    };
    CatalogError::Io { path, message }
}

fn catalog_io_error_from_io(path: PathBuf, error: std::io::Error) -> CatalogError {
    let is_perm = error.kind() == std::io::ErrorKind::PermissionDenied;
    let raw = error.to_string();
    let message = if is_perm && !raw.contains("Full Disk Access") {
        format!("{raw}; {}", macos_tcc_remediation_hint(&path))
    } else {
        raw
    };
    CatalogError::Io { path, message }
}

impl CatalogError {
    pub fn is_permission_denied(&self) -> bool {
        match self {
            Self::Io { message, .. } => is_permission_denied_message(message),
            _ => false,
        }
    }
}

static PERMISSION_DENIED_CAUSE: std::sync::OnceLock<std::io::Error> = std::sync::OnceLock::new();

impl std::error::Error for CatalogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if self.is_permission_denied() {
            Some(PERMISSION_DENIED_CAUSE.get_or_init(|| {
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied")
            }))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogIoStats {
    pub directories_visited: usize,
    pub metadata_candidates: usize,
    pub files_opened: usize,
    pub header_lines_read: usize,
    pub header_bytes_read: usize,
    /// Kept explicit so tests and callers can prove locate-before-parse.
    pub body_reads: usize,
    pub rejected_paths: usize,
    /// `realpath` calls made while listing directories. The hot walk of an
    /// already-validated catalog root must stay at zero: one canonicalize per
    /// directory was half of `aicx catalog refresh`.
    pub canonicalize_calls: usize,
}

#[derive(Debug)]
pub struct CatalogLookup {
    pub result: Result<ResolvedSource, CatalogError>,
    pub stats: CatalogIoStats,
}

#[derive(Debug)]
pub struct CatalogScan {
    pub result: Result<Vec<CatalogSource>, CatalogError>,
    pub stats: CatalogIoStats,
}

#[derive(Debug, Clone)]
pub struct SessionCatalog {
    agent: AgentKind,
    root: PathBuf,
    max_depth: usize,
}

#[derive(Debug, Clone)]
struct CandidatePath {
    path: PathBuf,
    filename_aliases: Vec<String>,
    filename_uuid: Option<String>,
    fingerprint: SourceFingerprint,
}

/// Device and inode recorded when a directory was first seen from its parent
/// handle. Descent re-opens through the retained root handle, one component at
/// a time and without following links, and continues only when this identity
/// still matches.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DirIdentity {
    dev: u64,
    ino: u128,
}

struct ListedChild {
    name: std::ffi::OsString,
    kind: ListedKind,
    identity: Option<DirIdentity>,
}

enum ListedKind {
    Directory,
    File,
    Other,
}

fn open_absolute_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut names = Vec::new();
        for component in path.components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => names.push(name.to_os_string()),
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "non-normal component in catalog root",
                    ));
                }
            }
        }
        // Ancestors only need search permission. `O_PATH` (Linux) opens them
        // without read. The catalog root itself is enumerated, so it is opened
        // read-only.
        let mut current =
            open_unix_dir(libc::AT_FDCWD, std::ffi::OsStr::new("/"), names.is_empty())?;
        if names.is_empty() {
            return Ok(current);
        }
        let leaf = names.pop().expect("names is non-empty");
        for name in &names {
            current = open_unix_dir(current.as_raw_fd(), name, false)?;
        }
        open_unix_dir(current.as_raw_fd(), &leaf, true)
    }
    #[cfg(not(unix))]
    {
        let mut volume = PathBuf::new();
        let mut names = Vec::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => {
                    volume.push(component.as_os_str());
                }
                Component::CurDir => {}
                Component::Normal(name) => names.push(name.to_os_string()),
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "non-normal component in catalog root",
                    ));
                }
            }
        }
        if volume.as_os_str().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "catalog root has no volume",
            ));
        }
        let mut current = open_windows_noreparse(&volume)?;
        for name in names {
            current = open_child_nofollow(&current, &name)?;
        }
        Ok(current)
    }
}

fn open_relative_nofollow(root: &std::fs::File, relative: &Path) -> std::io::Result<std::fs::File> {
    let mut current = root.try_clone()?;
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => current = open_child_nofollow(&current, name)?,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "non-normal component under catalog root",
                ));
            }
        }
    }
    Ok(current)
}

fn open_child_nofollow(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        open_unix_dir(parent.as_raw_fd(), name, true)
    }
    #[cfg(not(unix))]
    {
        open_windows_child(parent, name)
    }
}

/// Open one directory entry without following a symlink or junction.
fn open_file_nofollow(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        let c_name = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "file name contains an interior NUL",
            )
        })?;
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(unsafe { std::fs::File::from_raw_fd(fd) })
        }
    }
    #[cfg(not(unix))]
    {
        open_windows_file(parent, name)
    }
}

#[cfg(unix)]
fn unix_dir_flags(readable: bool) -> libc::c_int {
    let access = if readable {
        libc::O_RDONLY
    } else {
        // Search-only. Linux `O_PATH` does not require read permission.
        // Platforms without it still open read-only.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            libc::O_PATH
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            libc::O_RDONLY
        }
    };
    access | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
}

#[cfg(unix)]
fn open_unix_dir(
    dirfd: libc::c_int,
    name: &std::ffi::OsStr,
    readable: bool,
) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let c_name = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "directory name contains an interior NUL",
        )
    })?;
    // SAFETY: `dirfd` is `AT_FDCWD` or an open directory we own. `c_name` is a
    // NUL-terminated name. `O_NOFOLLOW` applies to that one component, so an
    // ancestor swap cannot be followed by opening the full path later.
    let fd = unsafe { libc::openat(dirfd, c_name.as_ptr(), unix_dir_flags(readable)) };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        // SAFETY: `openat` returned a fresh fd. `File` closes it.
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    }
}

#[cfg(not(unix))]
fn open_windows_noreparse(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if windows_is_reparse(&file)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "catalog directory is a reparse point",
        ));
    }
    Ok(file)
}

fn dir_identity(dir: &std::fs::File) -> std::io::Result<DirIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = dir.metadata()?;
        Ok(DirIdentity {
            dev: meta.dev(),
            ino: u128::from(meta.ino()),
        })
    }
    #[cfg(not(unix))]
    {
        windows_handle_identity(dir)
    }
}

fn containment_open_failed(error: &std::io::Error) -> bool {
    if matches!(
        error.kind(),
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotFound
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Names inside an already-open directory. The descriptor was opened no-follow,
/// so a symlink that replaced this path after discovery is not what we list.
fn list_opened_dir(dir: &std::fs::File) -> std::io::Result<Vec<ListedChild>> {
    #[cfg(unix)]
    {
        list_opened_dir_unix(dir)
    }
    #[cfg(not(unix))]
    {
        list_opened_dir_windows(dir)
    }
}

#[cfg(unix)]
fn list_opened_dir_unix(dir: &std::fs::File) -> std::io::Result<Vec<ListedChild>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    // SAFETY: `dir.file` is an open directory descriptor. `F_DUPFD_CLOEXEC`
    // returns a new fd; `fdopendir` takes ownership of that duplicate only.
    let fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is a live directory fd. A null return means `fdopendir`
    // failed and did not take ownership, so the duplicate is closed below.
    let dirp = unsafe { libc::fdopendir(fd) };
    if dirp.is_null() {
        unsafe { libc::close(fd) };
        return Err(std::io::Error::last_os_error());
    }
    let mut children = Vec::new();
    let read = (|| {
        loop {
            clear_errno();
            // SAFETY: `dirp` is a live `DIR*`. `d_name` is only read before the
            // next `readdir` or `closedir`.
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error().unwrap_or(0) != 0 {
                    return Err(error);
                }
                return Ok(());
            }
            let name_c = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let bytes = name_c.to_bytes();
            if bytes.is_empty() || bytes == b"." || bytes == b".." {
                continue;
            }
            // SAFETY: `libc::stat` is a plain C struct. `fstatat` writes every
            // field the classifier reads before those fields are used.
            let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
            // SAFETY: `name_c` is a NUL-terminated directory entry name.
            // `AT_SYMLINK_NOFOLLOW` stats the entry itself, not a link target.
            let rc = unsafe {
                libc::fstatat(
                    dir.as_raw_fd(),
                    name_c.as_ptr(),
                    &mut stat,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc != 0 {
                let error = std::io::Error::last_os_error();
                // A name that vanished between `readdir` and `fstatat` is not
                // an incomplete scan. `EIO` and `ESTALE` are.
                if error.kind() == std::io::ErrorKind::NotFound {
                    continue;
                }
                return Err(error);
            }
            let (kind, identity) = match stat.st_mode & libc::S_IFMT {
                libc::S_IFDIR => (
                    ListedKind::Directory,
                    Some(DirIdentity {
                        dev: stat.st_dev as u64,
                        ino: stat.st_ino as u128,
                    }),
                ),
                libc::S_IFREG => (ListedKind::File, None),
                _ => (ListedKind::Other, None),
            };
            children.push(ListedChild {
                name: std::ffi::OsStr::from_bytes(bytes).to_os_string(),
                kind,
                identity,
            });
        }
    })();
    // SAFETY: `dirp` came from `fdopendir` and has not been closed yet.
    unsafe { libc::closedir(dirp) };
    read?;
    Ok(children)
}

#[cfg(unix)]
fn clear_errno() {
    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location() = 0;
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg(not(unix))]
fn list_opened_dir_windows(dir: &std::fs::File) -> std::io::Result<Vec<ListedChild>> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_BOTH_DIR_INFO, FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo,
        GetFileInformationByHandleEx,
    };

    let parent = windows_handle_identity(dir)?;
    let mut storage = vec![0u64; 8 * 1024];
    let mut restart = true;
    let mut children = Vec::new();
    loop {
        let class = if restart {
            FileIdBothDirectoryRestartInfo
        } else {
            FileIdBothDirectoryInfo
        };
        // SAFETY: `dir` is an open directory handle. `storage` is writable and
        // its byte length is passed through. Entries are read only after a
        // successful call.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.as_raw_handle(),
                class,
                storage.as_mut_ptr().cast(),
                (storage.len() * std::mem::size_of::<u64>()) as u32,
            )
        };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(error);
        }
        restart = false;
        let mut offset = 0usize;
        loop {
            if offset + std::mem::size_of::<FILE_ID_BOTH_DIR_INFO>() > storage.len() * 8 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "directory entry exceeded the enumeration buffer",
                ));
            }
            // SAFETY: `offset` addresses a `FILE_ID_BOTH_DIR_INFO` written by
            // the successful call above. `FileName` is read for `FileNameLength`
            // bytes and stays inside that returned buffer.
            let info = unsafe {
                &*storage
                    .as_ptr()
                    .cast::<FILE_ID_BOTH_DIR_INFO>()
                    .byte_add(offset)
            };
            let name_bytes = info.FileNameLength as usize;
            if !name_bytes.is_multiple_of(2) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "directory entry name length is not UTF-16",
                ));
            }
            let name = std::ffi::OsString::from_wide(unsafe {
                std::slice::from_raw_parts(info.FileName.as_ptr(), name_bytes / 2)
            });
            if name != "." && name != ".." {
                const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
                let (kind, identity) = if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    (ListedKind::Other, None)
                } else if info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                    (
                        ListedKind::Directory,
                        Some(DirIdentity {
                            dev: parent.dev,
                            ino: info.FileId as u64 as u128,
                        }),
                    )
                } else {
                    (ListedKind::File, None)
                };
                children.push(ListedChild {
                    name,
                    kind,
                    identity,
                });
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }
    }
    Ok(children)
}

#[cfg(not(unix))]
fn windows_handle_identity(dir: &std::fs::File) -> std::io::Result<DirIdentity> {
    use std::mem::MaybeUninit;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: `dir` keeps the handle alive. The buffer has the C layout of
    // `BY_HANDLE_FILE_INFORMATION` and is read only after a successful call.
    let ok = unsafe { GetFileInformationByHandle(dir.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the call returned success, so `info` is initialized.
    let info = unsafe { info.assume_init() };
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "catalog directory is a reparse point",
        ));
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok(DirIdentity {
        dev: u64::from(info.dwVolumeSerialNumber),
        ino: u128::from(index),
    })
}

#[cfg(not(unix))]
fn windows_is_reparse(dir: &std::fs::File) -> std::io::Result<bool> {
    match windows_handle_identity(dir) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(true),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn open_windows_child(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    open_windows_relative(parent, name, true)
}

#[cfg(not(unix))]
fn open_windows_file(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    open_windows_relative(parent, name, false)
}

#[cfg(not(unix))]
fn open_windows_relative(
    parent: &std::fs::File,
    name: &std::ffi::OsStr,
    directory: bool,
) -> std::io::Result<std::fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};

    let wide: Vec<u16> = name.encode_wide().collect();
    if wide.is_empty() || wide.len() > (u16::MAX as usize) / 2 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "directory name is empty or too long",
        ));
    }
    let mut wide = wide;
    let name_str = UnicodeString {
        length: (wide.len() * 2) as u16,
        maximum_length: (wide.len() * 2) as u16,
        buffer: wide.as_mut_ptr(),
    };
    let attributes = ObjectAttributes {
        length: std::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: parent.as_raw_handle(),
        object_name: &name_str,
        attributes: 0x40, // OBJ_CASE_INSENSITIVE
        security_descriptor: std::ptr::null_mut(),
        security_quality_of_service: std::ptr::null_mut(),
    };
    let mut handle = std::ptr::null_mut();
    let mut status_block = IoStatusBlock {
        status: 0,
        information: 0,
    };
    const FILE_READ_DATA: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
    const FILE_OPEN: u32 = 1;
    const FILE_DIRECTORY_FILE: u32 = 0x1;
    const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
    const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
    const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let create_options = if directory {
        FILE_DIRECTORY_FILE
    } else {
        FILE_NON_DIRECTORY_FILE
    } | FILE_SYNCHRONOUS_IO_NONALERT
        | FILE_OPEN_REPARSE_POINT;
    // SAFETY: `parent` keeps the root handle alive. `name_str` points at
    // `wide` for the duration of the call. `NtCreateFile` writes `handle`
    // only on success.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attributes,
            &mut status_block,
            std::ptr::null_mut(),
            0,
            FILE_SHARE_ALL,
            FILE_OPEN,
            create_options,
            std::ptr::null_mut(),
            0,
        )
    };
    if status < 0 {
        return Err(nt_status_error(status));
    }
    // SAFETY: a non-negative status transfers ownership of `handle`.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    if windows_is_reparse(&file)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "catalog directory is a reparse point",
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn nt_status_error(status: i32) -> std::io::Error {
    const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
    const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034_u32 as i32;
    const STATUS_OBJECT_PATH_NOT_FOUND: i32 = 0xC000_003A_u32 as i32;
    const STATUS_STOPPED_ON_SYMLINK: i32 = 0x8000_002D_u32 as i32;
    const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103_u32 as i32;
    match status {
        STATUS_ACCESS_DENIED => std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "catalog directory is not searchable",
        ),
        STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => {
            std::io::Error::new(std::io::ErrorKind::NotFound, "catalog directory is gone")
        }
        STATUS_STOPPED_ON_SYMLINK | STATUS_NOT_A_DIRECTORY => std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "catalog directory is a reparse point",
        ),
        other => std::io::Error::other(format!("NtCreateFile status {other:#x}")),
    }
}

#[cfg(not(unix))]
#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[cfg(not(unix))]
#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: *mut core::ffi::c_void,
    object_name: *const UnicodeString,
    attributes: u32,
    security_descriptor: *mut core::ffi::c_void,
    security_quality_of_service: *mut core::ffi::c_void,
}

#[cfg(not(unix))]
#[repr(C)]
struct IoStatusBlock {
    status: isize,
    information: usize,
}

#[cfg(not(unix))]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        file_handle: *mut *mut core::ffi::c_void,
        desired_access: u32,
        object_attributes: *const ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *mut i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *mut core::ffi::c_void,
        ea_length: u32,
    ) -> i32;
}

#[cfg(all(test, unix))]
#[derive(Clone)]
enum DescentSwap {
    /// Replace this exact directory with a symlink to `outside`.
    Leaf {
        directory: PathBuf,
        outside: PathBuf,
    },
    /// Move this directory's parent outside the root and leave a symlink
    /// behind, preserving the leaf inode.
    Ancestor {
        directory: PathBuf,
        outside: PathBuf,
    },
}

// Per-thread so parallel catalog tests cannot overwrite each other's fixture.
#[cfg(all(test, unix))]
thread_local! {
    static DESCENT_SWAP: std::cell::RefCell<Option<DescentSwap>> =
        const { std::cell::RefCell::new(None) };
    static STRIP_SEARCH_ON: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
    static POST_OPEN_SWAP: std::cell::RefCell<Option<(PathBuf, PathBuf)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
fn note_before_descent(path: &Path) {
    let swap = DESCENT_SWAP.with(|slot| slot.borrow().clone());
    let Some(swap) = swap else {
        return;
    };
    let (directory, outside, ancestor) = match &swap {
        DescentSwap::Leaf { directory, outside } => (directory, outside, false),
        DescentSwap::Ancestor { directory, outside } => (directory, outside, true),
    };
    if path != directory {
        return;
    }
    DESCENT_SWAP.with(|slot| *slot.borrow_mut() = None);
    if ancestor {
        let Some(parent) = path.parent() else {
            return;
        };
        let parked = outside.join("ancestor");
        if parked.exists() {
            return;
        }
        if fs::rename(parent, &parked).is_ok() {
            let _ = std::os::unix::fs::symlink(&parked, parent);
        }
        return;
    }
    let parked = path.with_file_name("antigravity-cli.real");
    if parked.exists() {
        return;
    }
    if fs::rename(path, &parked).is_ok() {
        let _ = std::os::unix::fs::symlink(outside, path);
    }
}

#[cfg(all(test, unix))]
fn note_after_open(path: &Path) {
    if let Some(expected) = STRIP_SEARCH_ON.with(|slot| slot.borrow().clone())
        && path == expected
        && let Ok(metadata) = fs::metadata(path)
    {
        let mut permissions = metadata.permissions();
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o644);
        let _ = fs::set_permissions(path, permissions);
    }
    let Some((directory, outside)) = POST_OPEN_SWAP.with(|slot| slot.borrow().clone()) else {
        return;
    };
    if path != directory {
        return;
    }
    POST_OPEN_SWAP.with(|slot| *slot.borrow_mut() = None);
    let Some(parked) = parked_sibling(path) else {
        return;
    };
    if parked.exists() {
        return;
    }
    if fs::rename(path, &parked).is_ok() {
        let _ = std::os::unix::fs::symlink(&outside, path);
    }
}

#[cfg(test)]
fn parked_sibling(path: &Path) -> Option<PathBuf> {
    let mut name = path.file_name()?.to_os_string();
    name.push(".real");
    Some(path.with_file_name(name))
}

#[cfg(not(all(test, unix)))]
fn note_before_descent(_path: &Path) {}

#[cfg(all(test, windows))]
#[derive(Clone)]
struct WindowsPostOpenSwap {
    directory: PathBuf,
    outside: PathBuf,
}

#[cfg(all(test, windows))]
thread_local! {
    static WINDOWS_POST_OPEN_SWAP: std::cell::RefCell<Option<WindowsPostOpenSwap>> =
        const { std::cell::RefCell::new(None) };
}

/// Replaces the opened directory with a junction after the handle exists, so a
/// path-based `read_dir` would enumerate the replacement and a handle-based
/// listing would not.
#[cfg(all(test, windows))]
fn note_after_open(path: &Path) {
    let Some(swap) = WINDOWS_POST_OPEN_SWAP.with(|slot| slot.borrow().clone()) else {
        return;
    };
    if path != swap.directory {
        return;
    }
    WINDOWS_POST_OPEN_SWAP.with(|slot| *slot.borrow_mut() = None);
    let Some(parked) = parked_sibling(path) else {
        return;
    };
    if parked.exists() {
        return;
    }
    if fs::rename(path, &parked).is_ok()
        && std::os::windows::fs::symlink_dir(&swap.outside, path).is_err()
    {
        // Directory junctions do not need SeCreateSymbolicLinkPrivilege.
        // `symlink_dir` does, and the hosted runner may not grant it.
        let _ = create_directory_junction(path, &swap.outside);
    }
}

#[cfg(all(test, windows))]
fn create_directory_junction(link: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    fs::create_dir(link)?;
    let target = fs::canonicalize(target)?;
    let mut substitute: Vec<u16> = std::ffi::OsStr::new(r"\??\").encode_wide().collect();
    let mut target_wide: Vec<u16> = target.as_os_str().encode_wide().collect();
    if target_wide.len() >= 4
        && target_wide[0] == '\\' as u16
        && target_wide[1] == '\\' as u16
        && target_wide[2] == '?' as u16
        && target_wide[3] == '\\' as u16
    {
        target_wide.drain(0..4);
    }
    substitute.extend(target_wide);
    if substitute.last().copied() != Some('\\' as u16) {
        substitute.push('\\' as u16);
    }
    let print: Vec<u16> = target.as_os_str().encode_wide().collect();
    let sub_bytes = u16::try_from(substitute.len() * 2).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "junction target is too long",
        )
    })?;
    let print_bytes = u16::try_from(print.len() * 2).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "junction target is too long",
        )
    })?;
    let data_length = 8u16 + sub_bytes + print_bytes;
    let mut buf = Vec::new();
    buf.extend_from_slice(&0xA000_0003u32.to_le_bytes());
    buf.extend_from_slice(&data_length.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&sub_bytes.to_le_bytes());
    buf.extend_from_slice(&sub_bytes.to_le_bytes());
    buf.extend_from_slice(&print_bytes.to_le_bytes());
    for unit in substitute.iter().chain(print.iter()) {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(0x0200_0000 | 0x0020_0000)
        .open(link)?;
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            0x0009_00A4,
            buf.as_ptr().cast(),
            buf.len() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        let error = std::io::Error::last_os_error();
        let _ = fs::remove_dir(link);
        return Err(error);
    }
    Ok(())
}

#[cfg(all(test, windows))]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn DeviceIoControl(
        handle: *mut core::ffi::c_void,
        code: u32,
        in_buffer: *const core::ffi::c_void,
        in_size: u32,
        out_buffer: *mut core::ffi::c_void,
        out_size: u32,
        returned: *mut u32,
        overlapped: *mut core::ffi::c_void,
    ) -> i32;
}

#[cfg(not(any(all(test, unix), all(test, windows))))]
fn note_after_open(_path: &Path) {}

impl SessionCatalog {
    pub fn new(agent: AgentKind, root: impl AsRef<Path>) -> Result<Self, CatalogError> {
        let requested = root.as_ref();
        let root = sanitize::validate_dir_path(requested)
            .map_err(|error| catalog_io_error(requested.to_path_buf(), error))?;
        Ok(Self {
            agent,
            root,
            max_depth: if agent == AgentKind::Copilot {
                1
            } else {
                MAX_SCAN_DEPTH
            },
        })
    }

    pub fn resolve(&self, query: &str) -> Result<ResolvedSource, CatalogError> {
        self.resolve_with_stats(query).result
    }

    pub fn resolve_with_stats(&self, query: &str) -> CatalogLookup {
        let mut stats = CatalogIoStats::default();
        let result = self.resolve_inner(query, &mut stats);
        CatalogLookup { result, stats }
    }

    /// Rebuild the catalog from current directory metadata and bounded headers.
    /// No cache is retained, so add/remove/rename/content changes are observed
    /// on every call and cached state can never become correctness authority.
    pub fn scan_with_stats(&self) -> CatalogScan {
        self.scan_with_stats_and_progress(|_| {})
    }

    /// Rebuild the catalog while exposing live I/O counters to a progress sink.
    ///
    /// The callback is synchronous and must stay cheap. It is invoked after
    /// each visited directory and each probed source so callers can throttle
    /// display updates without guessing whether the scan is still alive.
    pub fn scan_with_stats_and_progress(
        &self,
        mut on_progress: impl FnMut(&CatalogIoStats),
    ) -> CatalogScan {
        let mut stats = CatalogIoStats::default();
        on_progress(&stats);
        let result = self.scan_sources_with_progress(&mut stats, &mut on_progress);
        on_progress(&stats);
        CatalogScan { result, stats }
    }

    fn resolve_inner(
        &self,
        query: &str,
        stats: &mut CatalogIoStats,
    ) -> Result<ResolvedSource, CatalogError> {
        let query = validate_identity(query)
            .ok_or_else(|| CatalogError::InvalidQuery(query.to_string()))?;
        let candidates = self.collect_candidate_paths(stats)?;

        // A filename UUID is the physical source authority. Exact UUID lookup
        // can therefore open only the matching header and avoid touching an
        // arbitrarily large unrelated corpus.
        //
        // Cursor stores that same filename UUID once per project the
        // conversation touched. Those copies are one session. Every other
        // agent still treats two physical files with one filename UUID as
        // ambiguity — a shared catalog must not collapse unrelated sessions.
        let uuid_matches: Vec<&CandidatePath> = candidates
            .iter()
            .filter(|candidate| {
                candidate
                    .filename_uuid
                    .as_deref()
                    .is_some_and(|id| identity_eq(id, &query))
            })
            .collect();
        if uuid_matches.len() > 1 {
            if self.agent == AgentKind::Cursor && is_uuid(&query) {
                return self.resolve_cursor_same_id_project_copies(
                    query,
                    &uuid_matches,
                    candidates.len(),
                    stats,
                );
            }
            let mut summaries = uuid_matches
                .into_iter()
                .map(|candidate| CatalogCandidateSummary {
                    source_id: candidate.filename_uuid.clone().unwrap_or_default(),
                    logical_session_id: None,
                    path: candidate.path.clone(),
                    identity_inferred: true,
                })
                .collect::<Vec<_>>();
            summaries.sort();
            return Err(CatalogError::Ambiguous {
                query,
                candidates: summaries,
            });
        }
        if let Some(candidate) = uuid_matches.first() {
            let source =
                self.probe_candidate(candidate, stats)?
                    .ok_or_else(|| CatalogError::Missing {
                        query: query.clone(),
                        agent: self.agent,
                        candidates_scanned: candidates.len(),
                    })?;
            return Ok(ResolvedSource {
                query,
                matched_by: MatchKind::ExactSourceId,
                source,
                substitution_notice: None,
            });
        }

        let sources = self.probe_candidates(&candidates, stats)?;
        resolve_from_sources(self.agent, query, sources)
    }

    /// Cursor writes `<project>/agent-transcripts/<uuid>/<uuid>.jsonl` for
    /// every project a conversation touched. The filename UUID is one session
    /// id, so an exact full-id query prefers more messages in the bounded
    /// identity probe, then byte length, freshness, and the smaller path.
    /// This inspects each matching header, never unrelated conversation bodies.
    /// Prefix collisions of different ids never reach this function.
    fn resolve_cursor_same_id_project_copies(
        &self,
        query: String,
        matches: &[&CandidatePath],
        candidates_scanned: usize,
        stats: &mut CatalogIoStats,
    ) -> Result<ResolvedSource, CatalogError> {
        let copies = matches.len();
        let mut ranked = Vec::with_capacity(copies);
        for candidate in matches {
            let mut message_count = 0;
            if let Some(source) =
                self.probe_candidate_with_message_count(candidate, stats, &mut message_count)?
            {
                ranked.push((message_count, source));
            }
        }
        ranked.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| right.1.fingerprint.len.cmp(&left.1.fingerprint.len))
                .then_with(|| {
                    right
                        .1
                        .fingerprint
                        .modified_unix_nanos
                        .cmp(&left.1.fingerprint.modified_unix_nanos)
                })
                .then_with(|| left.1.path.cmp(&right.1.path))
        });
        let source = ranked
            .into_iter()
            .next()
            .map(|(_, source)| source)
            .ok_or_else(|| CatalogError::Missing {
                query: query.clone(),
                agent: self.agent,
                candidates_scanned,
            })?;
        let kept = source.path.display().to_string();
        Ok(ResolvedSource {
            query: query.clone(),
            matched_by: MatchKind::ExactSourceId,
            source,
            substitution_notice: Some(format!(
                "substituted: {query} kept most complete of {copies} cursor project copies (bounded message count, then bytes and newest) → {kept}"
            )),
        })
    }

    fn scan_sources_with_progress(
        &self,
        stats: &mut CatalogIoStats,
        on_progress: &mut dyn FnMut(&CatalogIoStats),
    ) -> Result<Vec<CatalogSource>, CatalogError> {
        let candidates = self.collect_candidate_paths_with_progress(stats, on_progress)?;
        self.probe_candidates_with_progress(&candidates, stats, on_progress)
    }

    fn collect_candidate_paths(
        &self,
        stats: &mut CatalogIoStats,
    ) -> Result<Vec<CandidatePath>, CatalogError> {
        self.collect_candidate_paths_with_progress(stats, &mut |_| {})
    }

    /// Rebuild `directory` from the validated root plus normal path components.
    ///
    /// `canonicalize_calls` increments only immediately before
    /// `read_dir_validated`. This walk does not call it.
    fn path_under_validated_root(&self, directory: &Path) -> Result<PathBuf, CatalogError> {
        let relative = directory.strip_prefix(&self.root).map_err(|_| {
            catalog_io_error_from_io(
                directory.to_path_buf(),
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "catalog walk escaped the validated root",
                ),
            )
        })?;
        let mut safe = self.root.clone();
        for component in relative.components() {
            match component {
                Component::Normal(segment) => safe.push(segment),
                Component::CurDir => {}
                _ => {
                    return Err(catalog_io_error_from_io(
                        directory.to_path_buf(),
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "non-normal path component under catalog root",
                        ),
                    ));
                }
            }
        }
        Ok(safe)
    }

    fn collect_candidate_paths_with_progress(
        &self,
        stats: &mut CatalogIoStats,
        on_progress: &mut dyn FnMut(&CatalogIoStats),
    ) -> Result<Vec<CandidatePath>, CatalogError> {
        let root_dir = open_absolute_nofollow(&self.root)
            .map_err(|error| catalog_io_error_from_io(self.root.clone(), error))?;
        let root_identity = dir_identity(&root_dir)
            .map_err(|error| catalog_io_error_from_io(self.root.clone(), error))?;
        let mut pending = vec![(PathBuf::new(), 0usize, root_identity)];
        let mut paths = BTreeMap::new();

        while let Some((relative, depth, expected)) = pending.pop() {
            stats.directories_visited += 1;
            let directory = if relative.as_os_str().is_empty() {
                self.root.clone()
            } else {
                self.root.join(&relative)
            };
            // Runs only in tests. The leaf and ancestor swaps happen after the
            // directory was queued and before this no-follow open.
            note_before_descent(&directory);
            let safe = self.path_under_validated_root(&directory)?;
            let opened = match open_relative_nofollow(&root_dir, &relative) {
                Ok(opened) => opened,
                Err(error)
                    if !relative.as_os_str().is_empty() && containment_open_failed(&error) =>
                {
                    stats.rejected_paths += 1;
                    continue;
                }
                Err(error) => return Err(catalog_io_error_from_io(safe, error)),
            };
            let actual = match dir_identity(&opened) {
                Ok(actual) => actual,
                Err(error)
                    if !relative.as_os_str().is_empty() && containment_open_failed(&error) =>
                {
                    stats.rejected_paths += 1;
                    continue;
                }
                Err(error) => return Err(catalog_io_error_from_io(safe, error)),
            };
            if actual != expected {
                if relative.as_os_str().is_empty() {
                    return Err(catalog_io_error_from_io(
                        safe,
                        std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "catalog root changed between validation and descent",
                        ),
                    ));
                }
                stats.rejected_paths += 1;
                continue;
            }
            note_after_open(&directory);
            let children = match list_opened_dir(&opened) {
                Ok(children) => children,
                // `EIO` and permission errors are incomplete scans, not
                // containment rejections. Swallowing them would report success
                // with a missing subtree.
                Err(error) => return Err(catalog_io_error_from_io(safe, error)),
            };
            for child in children {
                if child.name == "." || child.name == ".." {
                    stats.rejected_paths += 1;
                    continue;
                }
                let path = safe.join(&child.name);
                match child.kind {
                    ListedKind::Other => {
                        stats.rejected_paths += 1;
                    }
                    ListedKind::Directory => {
                        if depth < self.max_depth
                            && let Some(identity) = child.identity
                        {
                            let child_relative = if relative.as_os_str().is_empty() {
                                PathBuf::from(&child.name)
                            } else {
                                relative.join(&child.name)
                            };
                            pending.push((child_relative, depth + 1, identity));
                        }
                    }
                    ListedKind::File => {
                        if self
                            .agent
                            .accepts_extension(path.extension().and_then(|ext| ext.to_str()))
                            && self.agent.is_primary_source_file(&path)
                        {
                            // Stat through the directory handle. `path` may
                            // already be a symlink or junction by the time the
                            // name is known.
                            let fingerprint =
                                match source_bundle_fingerprint_at(&opened, &child.name, &path) {
                                    Ok(fingerprint) => fingerprint,
                                    Err(error)
                                        if error.kind() == std::io::ErrorKind::PermissionDenied
                                            || matches!(
                                                self.agent,
                                                AgentKind::Copilot
                                                    | AgentKind::Omp
                                                    | AgentKind::Agy
                                            ) =>
                                    {
                                        return Err(catalog_io_error_from_io(path, error));
                                    }
                                    Err(_) => {
                                        stats.rejected_paths += 1;
                                        continue;
                                    }
                                };
                            paths.insert(path, fingerprint);
                        }
                    }
                }
            }
            stats.metadata_candidates = paths.len();
            on_progress(stats);
        }

        let mut candidates = Vec::with_capacity(paths.len());
        for (path, fingerprint) in paths {
            let mut filename_aliases = if self.agent == AgentKind::Copilot {
                // Every Copilot source is called events.jsonl; exposing that
                // stem as an alias would make unrelated sessions ambiguous.
                Vec::new()
            } else {
                filename_aliases(&path)
            };
            let filename_uuid = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(uuid_from_filename)
                .map(str::to_ascii_lowercase)
                .or_else(|| {
                    // Grok layout: `…/<cwd-encoded>/<session-uuid>/chat_history.jsonl`.
                    // The physical session id lives on the parent directory, not the
                    // chat filename stem — surface it so ExactSourceId resolves.
                    if self.agent == AgentKind::Grok {
                        path.parent()
                            .and_then(|parent| parent.file_name())
                            .and_then(|name| name.to_str())
                            .filter(|name| is_uuid(name))
                            .map(|name| name.to_ascii_lowercase())
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    (self.agent == AgentKind::Copilot)
                        .then(|| {
                            path.parent()
                                .and_then(Path::file_name)
                                .and_then(|name| name.to_str())
                                .filter(|name| is_copilot_source_id(name))
                                .map(str::to_owned)
                        })
                        .flatten()
                })
                .or_else(|| {
                    // Kimi layout: `…/wd_<slug>_<hex>/session_<uuid>/agents/<agentId>/wire.jsonl`.
                    // The session uuid lives three directories up and every lane
                    // shares it, so the main lane claims the bare uuid while
                    // subagent lanes take the scoped `<uuid>:<agentId>` form —
                    // an ExactSourceId query for the session uuid lands on the
                    // operator conversation, never ambiguous across lanes.
                    (self.agent == AgentKind::Kimi)
                        .then(|| kimi_source_identity(&path))
                        .flatten()
                })
                .or_else(|| {
                    // Junie layout: `…/sessions/session-<id>/events.jsonl`. The
                    // session id lives on the parent directory behind a
                    // `session-` prefix, and the bare `<id>` is what junie
                    // tooling and `aicx sessions list` print — so it must
                    // resolve as ExactSourceId (round-trip contract: every id
                    // the catalog surface prints is accepted back).
                    (self.agent == AgentKind::Junie)
                        .then(|| junie_source_identity(&path))
                        .flatten()
                });
            if let Some(ref uuid) = filename_uuid {
                filename_aliases.push(uuid.clone());
            }
            if self.agent == AgentKind::Junie
                && let Some(session_dir) = path
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|name| name.to_str())
                    .filter(|name| name.starts_with("session-"))
                    .and_then(validate_identity)
            {
                // The prefixed directory name stays a paste-friendly alias.
                filename_aliases.push(session_dir);
            }
            dedupe_ordered(&mut filename_aliases);
            if filename_aliases.is_empty() {
                stats.rejected_paths += 1;
                continue;
            }
            candidates.push(CandidatePath {
                path,
                filename_aliases,
                filename_uuid,
                fingerprint,
            });
            on_progress(stats);
        }
        candidates.sort_by(|left, right| left.path.cmp(&right.path));
        stats.metadata_candidates = candidates.len();
        on_progress(stats);
        Ok(candidates)
    }

    fn probe_candidates(
        &self,
        candidates: &[CandidatePath],
        stats: &mut CatalogIoStats,
    ) -> Result<Vec<CatalogSource>, CatalogError> {
        self.probe_candidates_with_progress(candidates, stats, &mut |_| {})
    }

    /// Hot-window scan: walk + stat every candidate (cheap), but open bounded
    /// headers ONLY for candidates whose mtime falls inside the window. The
    /// full probe pass costs minutes on real roots; a hot query cannot pay it.
    pub fn scan_hot_window(&self, cutoff_unix_ns: u128) -> Result<HotWindowScan, CatalogError> {
        self.scan_hot_window_skipping(cutoff_unix_ns, &|_, _| false)
    }

    /// The same walk, with the caller allowed to declare a candidate already
    /// known — a path whose fingerprint the census already holds unchanged.
    ///
    /// Freshness alone is not a reason to re-read: on a warm census most of
    /// the window is sessions nothing has touched since the last pass, and
    /// their bounded header re-derives byte-identical identity. Skipping them
    /// is what separates a hot refresh from a rebuild. They still count into
    /// `total_candidates` — the walk did see them.
    pub fn scan_hot_window_skipping(
        &self,
        cutoff_unix_ns: u128,
        is_known: &dyn Fn(&Path, &SourceFingerprint) -> bool,
    ) -> Result<HotWindowScan, CatalogError> {
        Ok(self
            .scan_hot_window_with_rejections(cutoff_unix_ns, is_known)?
            .0)
    }

    /// Return the number of failed bounded header probes alongside the scan.
    pub(crate) fn scan_hot_window_with_rejections(
        &self,
        cutoff_unix_ns: u128,
        is_known: &dyn Fn(&Path, &SourceFingerprint) -> bool,
    ) -> Result<(HotWindowScan, usize), CatalogError> {
        let mut stats = CatalogIoStats::default();
        let candidates = self.collect_candidate_paths(&mut stats)?;
        let total_candidates = candidates.len();
        let newest_modified_unix_nanos = candidates
            .iter()
            .map(|candidate| candidate.fingerprint.modified_unix_nanos)
            .max();
        let fresh: Vec<CandidatePath> = candidates
            .into_iter()
            .filter(|candidate| candidate.fingerprint.modified_unix_nanos >= cutoff_unix_ns)
            .filter(|candidate| !is_known(&candidate.path, &candidate.fingerprint))
            .collect();
        let fresh_sources = self.probe_candidates(&fresh, &mut stats)?;
        let rejected = fresh.len() - fresh_sources.len();
        Ok((
            HotWindowScan {
                total_candidates,
                newest_modified_unix_nanos,
                fresh_sources,
            },
            rejected,
        ))
    }

    fn probe_candidates_with_progress(
        &self,
        candidates: &[CandidatePath],
        stats: &mut CatalogIoStats,
        on_progress: &mut dyn FnMut(&CatalogIoStats),
    ) -> Result<Vec<CatalogSource>, CatalogError> {
        let mut sources = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            match self.probe_candidate(candidate, stats) {
                Ok(Some(source)) => sources.push(source),
                Err(error @ CatalogError::Io { .. })
                    if error.is_permission_denied()
                        || matches!(
                            self.agent,
                            AgentKind::Copilot | AgentKind::Omp | AgentKind::Agy
                        ) =>
                {
                    return Err(error);
                }
                Ok(None) | Err(CatalogError::Io { .. }) => stats.rejected_paths += 1,
                Err(error) => return Err(error),
            }
            on_progress(stats);
        }
        sources.sort_by(|left, right| {
            left.source_id
                .cmp(&right.source_id)
                .then_with(|| left.path.cmp(&right.path))
        });
        Ok(sources)
    }

    fn probe_candidate(
        &self,
        candidate: &CandidatePath,
        stats: &mut CatalogIoStats,
    ) -> Result<Option<CatalogSource>, CatalogError> {
        self.probe_candidate_with_message_count(candidate, stats, &mut 0)
    }

    fn probe_candidate_with_message_count(
        &self,
        candidate: &CandidatePath,
        stats: &mut CatalogIoStats,
        message_count: &mut usize,
    ) -> Result<Option<CatalogSource>, CatalogError> {
        // SQLite conversation files are not JSONL. Reading them as text
        // fails on the first non-UTF-8 byte. The filename UUID is the
        // catalog identity; the body is opened later, read-only, by the
        // agy materializer.
        if self.agent == AgentKind::Agy {
            let Some(source_id) = candidate.filename_uuid.clone() else {
                return Ok(None);
            };
            return Ok(Some(CatalogSource {
                agent: self.agent,
                source_id,
                logical_session_id: None,
                aliases: Vec::new(),
                filename_aliases: candidate.filename_aliases.clone(),
                scoped_children: Vec::new(),
                path: candidate.path.clone(),
                identity_inferred: true,
                fingerprint: candidate.fingerprint.clone(),
                header_truncated: false,
            }));
        }
        let file = sanitize::open_file_validated(&candidate.path)
            .map_err(|error| catalog_io_error(candidate.path.clone(), error))?;
        stats.files_opened += 1;
        let mut reader = BufReader::new(file.take(MAX_HEADER_BYTES as u64));
        let mut root_ids = Vec::new();
        let mut children = Vec::new();
        let mut json_prefix = String::new();
        let mut header_truncated = false;

        for _ in 0..MAX_HEADER_LINES {
            let Some(line) = sanitize::read_line_capped(&mut reader, MAX_HEADER_LINE_BYTES)
                .map_err(|error| catalog_io_error_from_io(candidate.path.clone(), error))?
            else {
                break;
            };
            stats.header_lines_read += 1;
            if line.exceeded {
                header_truncated = true;
                continue;
            }
            if json_prefix.len() + line.line.len() <= MAX_HEADER_BYTES {
                json_prefix.push_str(&line.line);
            }
            if let Ok(value) = serde_json::from_str::<Value>(line.line.trim()) {
                if self.agent == AgentKind::Cursor
                    && matches!(
                        value.get("role").and_then(Value::as_str),
                        Some("user" | "assistant")
                    )
                    && value.get("message").is_some_and(Value::is_object)
                {
                    *message_count += 1;
                }
                observe_record(self.agent, &value, &mut root_ids, &mut children);
            }
        }
        let bytes_read = MAX_HEADER_BYTES as u64 - reader.get_ref().limit();
        stats.header_bytes_read += bytes_read as usize;
        if bytes_read as usize == MAX_HEADER_BYTES {
            header_truncated = true;
        }

        if root_ids.is_empty()
            && let Ok(value) = serde_json::from_str::<Value>(&json_prefix)
        {
            observe_record(self.agent, &value, &mut root_ids, &mut children);
        }

        root_ids.retain(|id| validate_identity(id).is_some());
        children.retain(|child| validate_identity(&child.id).is_some());
        dedupe_ordered(&mut root_ids);
        dedupe_children_ordered(&mut children);

        let logical_session_id = root_ids.first().cloned();
        let stem_identity = candidate
            .path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(validate_identity);
        let Some(source_id) = candidate
            .filename_uuid
            .clone()
            .or_else(|| logical_session_id.clone())
            .or(stem_identity)
        else {
            return Ok(None);
        };
        let aliases = root_ids.into_iter().skip(1).collect();

        Ok(Some(CatalogSource {
            agent: self.agent,
            source_id,
            logical_session_id: logical_session_id.clone(),
            aliases,
            filename_aliases: candidate.filename_aliases.clone(),
            scoped_children: children,
            path: candidate.path.clone(),
            identity_inferred: logical_session_id.is_none(),
            fingerprint: candidate.fingerprint.clone(),
            header_truncated,
        }))
    }
}

pub(crate) fn resolve_from_sources(
    agent: AgentKind,
    query: String,
    sources: Vec<CatalogSource>,
) -> Result<ResolvedSource, CatalogError> {
    for (kind, predicate) in [
        (
            MatchKind::ExactSourceId,
            exact_source_id as fn(&CatalogSource, &str) -> bool,
        ),
        (MatchKind::ExactLogicalId, exact_logical_id),
        (MatchKind::ExactAlias, exact_alias),
        (MatchKind::ExactFilenameAlias, exact_filename_alias),
    ] {
        let matches = sources
            .iter()
            .filter(|source| predicate(source, &query))
            .collect::<Vec<_>>();
        if !matches.is_empty() {
            return one_or_ambiguous(query, kind, matches);
        }
    }

    let uuid_suffix_matches = sources
        .iter()
        .filter(|source| {
            is_uuid(&source.source_id)
                && query.len() >= 8
                && identity_ends_with(&source.source_id, &query)
        })
        .collect::<Vec<_>>();
    if !uuid_suffix_matches.is_empty() {
        return one_or_ambiguous(query, MatchKind::UuidSuffix, uuid_suffix_matches);
    }

    let matches = sources
        .iter()
        .filter(|source| source_matches_prefix(source, &query))
        .collect::<Vec<_>>();
    if matches.is_empty() {
        return Err(CatalogError::Missing {
            query,
            agent,
            candidates_scanned: sources.len(),
        });
    }
    one_or_ambiguous(query, MatchKind::UniquePrefix, matches)
}

fn one_or_ambiguous(
    query: String,
    kind: MatchKind,
    matches: Vec<&CatalogSource>,
) -> Result<ResolvedSource, CatalogError> {
    if matches.len() == 1 {
        let source = matches[0].clone();
        let substitution_notice = matches!(
            kind,
            MatchKind::ExactAlias
                | MatchKind::ExactFilenameAlias
                | MatchKind::UuidSuffix
                | MatchKind::UniquePrefix
        )
        .then(|| format!("substituted: {query} → {}", source.source_id));
        return Ok(ResolvedSource {
            query,
            matched_by: kind,
            source,
            substitution_notice,
        });
    }
    let mut candidates = matches
        .into_iter()
        .map(CatalogCandidateSummary::from)
        .collect::<Vec<_>>();
    candidates.sort();
    candidates.dedup();
    Err(CatalogError::Ambiguous { query, candidates })
}

fn exact_source_id(source: &CatalogSource, query: &str) -> bool {
    identity_eq(&source.source_id, query)
}

fn exact_logical_id(source: &CatalogSource, query: &str) -> bool {
    source
        .logical_session_id
        .as_deref()
        .is_some_and(|id| identity_eq(id, query))
}

fn exact_alias(source: &CatalogSource, query: &str) -> bool {
    source.aliases.iter().any(|id| identity_eq(id, query))
}

fn exact_filename_alias(source: &CatalogSource, query: &str) -> bool {
    source
        .filename_aliases
        .iter()
        .any(|id| identity_eq(id, query))
}

fn source_matches_prefix(source: &CatalogSource, query: &str) -> bool {
    identity_starts_with(&source.source_id, query)
        || source
            .logical_session_id
            .as_deref()
            .is_some_and(|id| identity_starts_with(id, query))
        || source
            .aliases
            .iter()
            .any(|id| identity_starts_with(id, query))
        || source
            .filename_aliases
            .iter()
            .any(|id| identity_starts_with(id, query))
}

fn observe_record(
    agent: AgentKind,
    value: &Value,
    root_ids: &mut Vec<String>,
    children: &mut Vec<ScopedChildIdentity>,
) {
    if let Some(items) = value.as_array() {
        for item in items {
            observe_record(agent, item, root_ids, children);
        }
        return;
    }
    let Some(object) = value.as_object() else {
        return;
    };

    if agent == AgentKind::Copilot {
        // Event ids and parentId form an event chain, not session identity.
        // Only session.start may assert the logical root id.
        if object.get("type").and_then(Value::as_str) == Some("session.start")
            && let Some(id) = object
                .get("data")
                .and_then(|data| data.get("sessionId"))
                .and_then(Value::as_str)
                .and_then(validate_identity)
        {
            root_ids.push(id);
        }
        return;
    }

    if agent == AgentKind::Omp {
        // Message ids are tree nodes inside one file. Only the session header
        // asserts the logical root. A generic `id` read would adopt the first
        // message id and split one transcript into a child.
        if object.get("type").and_then(Value::as_str) == Some("session")
            && let Some(id) = object
                .get("id")
                .and_then(Value::as_str)
                .and_then(validate_identity)
        {
            root_ids.push(id);
        }
        return;
    }

    if matches!(agent, AgentKind::Codex | AgentKind::Grok)
        && object.get("type").and_then(Value::as_str) == Some("session_meta")
    {
        if let Some(id) = object
            .get("payload")
            .and_then(|payload| payload.get("id"))
            .and_then(Value::as_str)
            .and_then(validate_identity)
        {
            root_ids.push(id);
        }
        return;
    }

    let id = object
        .get("sessionId")
        .or_else(|| object.get("session_id"))
        .and_then(Value::as_str)
        .and_then(validate_identity);
    if let Some(id) = id {
        if record_is_scoped_child(object) {
            let parent_id = object
                .get("parentSessionId")
                .or_else(|| object.get("parent_session_id"))
                .and_then(Value::as_str)
                .and_then(validate_identity);
            children.push(ScopedChildIdentity { id, parent_id });
        } else {
            root_ids.push(id);
        }
    }

    for key in ["subagent", "childSession", "child_session"] {
        let Some(child) = object.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(id) = child
            .get("sessionId")
            .or_else(|| child.get("session_id"))
            .or_else(|| child.get("id"))
            .and_then(Value::as_str)
            .and_then(validate_identity)
        else {
            continue;
        };
        let parent_id = child
            .get("parentSessionId")
            .or_else(|| child.get("parent_session_id"))
            .and_then(Value::as_str)
            .and_then(validate_identity);
        children.push(ScopedChildIdentity { id, parent_id });
    }
}

fn record_is_scoped_child(object: &serde_json::Map<String, Value>) -> bool {
    object
        .get("isSidechain")
        .or_else(|| object.get("is_sidechain"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || object.contains_key("agentId")
        || object.contains_key("subagentId")
        || object.contains_key("parentSessionId")
        || object.contains_key("parent_session_id")
}

fn filename_aliases(path: &Path) -> Vec<String> {
    let mut aliases = Vec::new();
    if let Some(filename) = path.file_name().and_then(|value| value.to_str())
        && let Some(filename) = validate_identity(filename)
    {
        aliases.push(filename);
    }
    if let Some(stem) = path.file_stem().and_then(|value| value.to_str())
        && let Some(stem) = validate_identity(stem)
    {
        aliases.push(stem.clone());
        if let Some(uuid) = uuid_from_filename(&stem) {
            aliases.push(uuid.to_ascii_lowercase());
        }
    }
    dedupe_ordered(&mut aliases);
    aliases
}

fn uuid_from_filename(stem: &str) -> Option<&str> {
    if is_uuid(stem) {
        return Some(stem);
    }
    let suffix = stem.get(stem.len().checked_sub(36)?..)?;
    let boundary = stem.len().checked_sub(37)?;
    (is_uuid(suffix)
        && stem
            .as_bytes()
            .get(boundary)
            .is_some_and(|byte| matches!(*byte, b'-' | b'_' | b'.')))
    .then_some(suffix)
}

/// Physical source identity for a Kimi `wire.jsonl`: the session uuid from
/// the `session_<uuid>` grandparent directory, scoped by the agent lane from
/// the parent directory. `agents/main` is the operator conversation and owns
/// the bare uuid; every other lane keeps its own append-only wire and gets
/// the `<uuid>:<agentId>` identity.
/// Physical source identity for a Junie session stream: the `<id>` from the
/// `session-<id>` parent directory. Junie addresses sessions by that bare id
/// (its own directory prefix is decoration), so the catalog resolves it as
/// ExactSourceId instead of demanding an id no surface ever prints.
fn junie_source_identity(path: &Path) -> Option<String> {
    let session_dir = path.parent()?.file_name()?.to_str()?;
    validate_identity(session_dir.strip_prefix("session-")?)
}

fn kimi_source_identity(path: &Path) -> Option<String> {
    // `…/wd_<slug>_<hex>/session_<uuid>/agents/<agentId>/wire.jsonl` — the
    // session uuid lives three directories up, behind a mandatory `agents/`
    // level that separates the operator lane (`main`) from subagent lanes.
    let agent_dir = path.parent()?.file_name()?.to_str()?;
    let agents_dir = path.parent()?.parent()?.file_name()?.to_str()?;
    if agents_dir != "agents" {
        return None;
    }
    let session_dir = path.parent()?.parent()?.parent()?.file_name()?.to_str()?;
    let uuid = session_dir.strip_prefix("session_")?;
    if !is_uuid(uuid) || validate_identity(agent_dir).is_none_or(|id| id != agent_dir) {
        return None;
    }
    let uuid = uuid.to_ascii_lowercase();
    if agent_dir == "main" {
        Some(uuid)
    } else {
        Some(format!("{uuid}:{agent_dir}"))
    }
}

pub(crate) use crate::uuid_shape::is_uuid;

fn validate_identity(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty()
        || value.len() > MAX_ID_BYTES
        || value == "."
        || value == ".."
        || value.contains("..")
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'@' | b'+')
        })
    {
        return None;
    }
    Some(value.to_string())
}

fn identity_eq(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn identity_starts_with(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
}

fn identity_ends_with(value: &str, suffix: &str) -> bool {
    value
        .get(value.len().saturating_sub(suffix.len())..)
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(suffix))
}

fn dedupe_ordered(values: &mut Vec<String>) {
    let mut seen = BTreeSet::new();
    values.retain(|value| seen.insert(value.to_ascii_lowercase()));
}

fn dedupe_children_ordered(values: &mut Vec<ScopedChildIdentity>) {
    let mut seen = BTreeSet::new();
    values.retain(|value| seen.insert(value.id.to_ascii_lowercase()));
}

#[cfg(test)]
mod copilot_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const ID: &str = "12345678-1234-1234-1234-123456789abc";

    fn root() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir()
            .join(format!(
                "aicx-copilot-catalog-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ))
            .join(".copilot")
            .join("session-state");
        fs::create_dir_all(root.join(ID)).unwrap();
        root
    }

    #[test]
    fn wide_tree_walk_does_not_canonicalize_or_follow_symlink_dirs() {
        static WIDE_N: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "aicx-wide-catalog-{}-{}",
            std::process::id(),
            WIDE_N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&base).unwrap();
        for index in 0..200 {
            fs::create_dir_all(base.join(format!("bucket-{index:03}")).join("nested")).unwrap();
        }
        let outside = std::env::temp_dir().join(format!(
            "aicx-wide-outside-{}-{}",
            std::process::id(),
            WIDE_N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.jsonl"), "{}\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, base.join("escape")).unwrap();

        let scan = SessionCatalog::new(AgentKind::Claude, &base)
            .unwrap()
            .scan_with_stats();
        let sources = scan.result.expect("wide tree scan");
        assert_eq!(scan.stats.canonicalize_calls, 0);
        assert!(
            scan.stats.directories_visited >= 401,
            "visited {}",
            scan.stats.directories_visited
        );
        #[cfg(unix)]
        assert!(scan.stats.rejected_paths >= 1);
        assert!(
            sources
                .iter()
                .all(|source| !source.path.starts_with(&outside))
        );
        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    /// Discovery records a real directory, then that path is replaced with a
    /// symlink before descent. The outside `.db` must not be admitted: agy
    /// would otherwise catalog it from metadata without a validated open.
    #[cfg(unix)]
    #[test]
    fn queued_directory_swapped_for_symlink_is_not_followed() {
        let kept_id = "11111111-1111-4111-8111-111111111111";
        let escaped_id = "22222222-2222-4222-8222-222222222222";
        let nonce = std::process::id();
        let base = std::env::temp_dir().join(format!("aicx-swap-catalog-{nonce}"));
        let outside = std::env::temp_dir().join(format!("aicx-swap-outside-{nonce}"));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        let kept = base
            .join("antigravity")
            .join("conversations")
            .join(format!("{kept_id}.db"));
        let escaped = outside
            .join("conversations")
            .join(format!("{escaped_id}.db"));
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::create_dir_all(escaped.parent().unwrap()).unwrap();
        fs::write(&kept, b"kept").unwrap();
        fs::write(&escaped, b"escaped").unwrap();
        fs::create_dir_all(base.join("antigravity-cli").join("conversations")).unwrap();
        struct ClearSwap;
        impl Drop for ClearSwap {
            fn drop(&mut self) {
                super::DESCENT_SWAP.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _clear = ClearSwap;
        let catalog = SessionCatalog::new(AgentKind::Agy, &base).unwrap();
        super::DESCENT_SWAP.with(|slot| {
            *slot.borrow_mut() = Some(super::DescentSwap::Leaf {
                directory: catalog.root.join("antigravity-cli"),
                outside: outside.clone(),
            });
        });

        let scan = catalog.scan_with_stats();
        let sources = scan.result.expect("swap scan");
        assert_eq!(scan.stats.canonicalize_calls, 0);
        assert!(
            sources.iter().any(|source| source.source_id == kept_id),
            "real sibling must still be cataloged: {sources:?}"
        );
        assert!(
            sources
                .iter()
                .all(|source| source.source_id != escaped_id && !source.path.starts_with(&outside)),
            "followed symlink admitted {sources:?}"
        );
        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    /// Moving a queued ancestor out of the root and leaving a symlink in its
    /// place keeps the leaf inode. Opening the full path with `O_NOFOLLOW`
    /// would follow that ancestor. Descent from the root handle must not.
    #[cfg(unix)]
    #[test]
    fn ancestor_swapped_for_symlink_is_not_followed() {
        let kept_id = "33333333-3333-4333-8333-333333333333";
        let escaped_id = "44444444-4444-4444-8444-444444444444";
        let nonce = std::process::id();
        let base = std::env::temp_dir().join(format!("aicx-ancestor-catalog-{nonce}"));
        let outside = std::env::temp_dir().join(format!("aicx-ancestor-outside-{nonce}"));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(&outside).unwrap();
        let kept = base
            .join("antigravity")
            .join("conversations")
            .join(format!("{kept_id}.db"));
        let escaped = base
            .join("ancestor")
            .join("antigravity-cli")
            .join("conversations")
            .join(format!("{escaped_id}.db"));
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::create_dir_all(escaped.parent().unwrap()).unwrap();
        fs::write(&kept, b"kept").unwrap();
        fs::write(&escaped, b"escaped").unwrap();
        struct ClearSwap;
        impl Drop for ClearSwap {
            fn drop(&mut self) {
                super::DESCENT_SWAP.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _clear = ClearSwap;
        let catalog = SessionCatalog::new(AgentKind::Agy, &base).unwrap();
        super::DESCENT_SWAP.with(|slot| {
            *slot.borrow_mut() = Some(super::DescentSwap::Ancestor {
                directory: catalog.root.join("ancestor").join("antigravity-cli"),
                outside: outside.clone(),
            });
        });

        let scan = catalog.scan_with_stats();
        let sources = scan.result.expect("ancestor swap scan");
        assert!(
            sources.iter().any(|source| source.source_id == kept_id),
            "sibling outside the swapped ancestor must stay: {sources:?}"
        );
        assert!(
            sources
                .iter()
                .all(|source| source.source_id != escaped_id && !source.path.starts_with(&outside)),
            "ancestor symlink admitted {sources:?}"
        );
        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    /// A directory fd can still be listed after search permission is removed.
    /// Child `fstatat` then fails with `EACCES`. That must fail the scan.
    #[cfg(unix)]
    #[test]
    fn unsearchable_directory_is_a_scan_error() {
        let nonce = std::process::id();
        let base = std::env::temp_dir().join(format!("aicx-unsearchable-{nonce}"));
        let _ = fs::remove_dir_all(&base);
        let locked = base.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("secret.jsonl"), "{}\n").unwrap();
        fs::write(base.join("visible.jsonl"), "{}\n").unwrap();
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                super::STRIP_SEARCH_ON.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _restore = Restore;
        let catalog = SessionCatalog::new(AgentKind::Claude, &base).unwrap();
        super::STRIP_SEARCH_ON.with(|slot| {
            *slot.borrow_mut() = Some(catalog.root.join("locked"));
        });

        let scan = catalog.scan_with_stats();
        assert!(
            scan.result
                .as_ref()
                .err()
                .is_some_and(CatalogError::is_permission_denied),
            "unsearchable directory was swallowed: {:?}",
            scan.result
        );
        let mut permissions = fs::metadata(&locked).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o755);
        fs::set_permissions(&locked, permissions).unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    /// Ancestors are opened search-only. Enumerated directories stay readable.
    #[cfg(target_os = "linux")]
    #[test]
    fn ancestor_components_open_with_o_path() {
        let search = super::unix_dir_flags(false);
        let readable = super::unix_dir_flags(true);
        assert_ne!(search & libc::O_PATH, 0);
        assert_eq!(readable & libc::O_PATH, 0);
        assert_ne!(search & libc::O_DIRECTORY, 0);
        assert_ne!(search & libc::O_NOFOLLOW, 0);
        assert_ne!(readable & libc::O_DIRECTORY, 0);
        assert_ne!(readable & libc::O_NOFOLLOW, 0);
    }

    /// An ancestor that is searchable but not readable must still open. The
    /// walk uses `O_PATH` for those components and `O_RDONLY` only for
    /// directories it enumerates.
    #[cfg(target_os = "linux")]
    #[test]
    fn execute_only_ancestor_still_scans() {
        let nonce = std::process::id();
        let base = std::env::temp_dir().join(format!("aicx-opath-{nonce}"));
        let _ = fs::remove_dir_all(&base);
        let gate = base.join("gate");
        let leaf = gate.join("leaf");
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("note.jsonl"), "{}\n").unwrap();
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                if let Ok(metadata) = fs::metadata(&self.0) {
                    let mut permissions = metadata.permissions();
                    use std::os::unix::fs::PermissionsExt;
                    permissions.set_mode(0o755);
                    let _ = fs::set_permissions(&self.0, permissions);
                }
                if let Some(parent) = self.0.parent() {
                    let _ = fs::remove_dir_all(parent);
                }
            }
        }
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&gate).unwrap().permissions();
        permissions.set_mode(0o111);
        fs::set_permissions(&gate, permissions).unwrap();
        let _restore = Restore(gate);

        let scan = SessionCatalog::new(AgentKind::Claude, &leaf)
            .unwrap()
            .scan_with_stats();
        let sources = scan.result.expect("execute-only ancestor scan");
        assert_eq!(sources.len(), 1, "{sources:?}");
    }

    /// The directory handle is already open when its path becomes a junction.
    /// The next descent reopens `antigravity-cli/conversations` from the root
    /// and rejects that junction, so the original child is omitted. The
    /// outside database must not be admitted either.
    #[cfg(windows)]
    #[test]
    fn opened_directory_replaced_by_junction_is_not_enumerated() {
        let kept_id = "55555555-5555-4555-8555-555555555555";
        let escaped_id = "66666666-6666-4666-8666-666666666666";
        let nonce = std::process::id();
        let base = std::env::temp_dir().join(format!("aicx-junction-catalog-{nonce}"));
        let outside = std::env::temp_dir().join(format!("aicx-junction-outside-{nonce}"));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        let kept = base
            .join("antigravity-cli")
            .join("conversations")
            .join(format!("{kept_id}.db"));
        let escaped = outside
            .join("conversations")
            .join(format!("{escaped_id}.db"));
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::create_dir_all(escaped.parent().unwrap()).unwrap();
        fs::write(&kept, b"kept").unwrap();
        fs::write(&escaped, b"escaped").unwrap();
        struct ClearSwap;
        impl Drop for ClearSwap {
            fn drop(&mut self) {
                super::WINDOWS_POST_OPEN_SWAP.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _clear = ClearSwap;
        let catalog = SessionCatalog::new(AgentKind::Agy, &base).unwrap();
        let replaced = catalog.root.join("antigravity-cli");
        super::WINDOWS_POST_OPEN_SWAP.with(|slot| {
            *slot.borrow_mut() = Some(super::WindowsPostOpenSwap {
                directory: replaced.clone(),
                outside: outside.clone(),
            });
        });

        let scan = catalog.scan_with_stats();
        let sources = scan.result.expect("junction scan");
        let parked = catalog.root.join("antigravity-cli.real");
        assert!(parked.exists(), "post-open replacement did not run");
        if windows_path_is_reparse(&replaced) {
            assert!(
                sources.iter().all(|source| {
                    source.source_id != kept_id
                        && source.source_id != escaped_id
                        && !source.path.starts_with(&outside)
                }),
                "replaced subtree was admitted: {sources:?}"
            );
        }
        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    /// The opened `conversations` directory is replaced before its `.db`
    /// children are fingerprinted. Listing the handle still sees the original
    /// name; the fingerprint must describe that file, not the outside file
    /// that now occupies the path.
    #[cfg(unix)]
    #[test]
    fn opened_conversations_fingerprint_ignores_replacement_symlink() {
        let kept_id = "77777777-7777-4777-8777-777777777777";
        let escaped_id = "88888888-8888-4888-8888-888888888888";
        let nonce = std::process::id();
        let base = std::env::temp_dir().join(format!("aicx-fp-catalog-{nonce}"));
        let outside = std::env::temp_dir().join(format!("aicx-fp-outside-{nonce}"));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        let conversations = base.join("antigravity-cli").join("conversations");
        fs::create_dir_all(&conversations).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(conversations.join(format!("{kept_id}.db")), b"kept").unwrap();
        fs::write(
            outside.join(format!("{kept_id}.db")),
            b"outside-database-body",
        )
        .unwrap();
        fs::write(outside.join(format!("{escaped_id}.db")), b"escaped").unwrap();
        struct ClearSwap;
        impl Drop for ClearSwap {
            fn drop(&mut self) {
                super::POST_OPEN_SWAP.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _clear = ClearSwap;
        let catalog = SessionCatalog::new(AgentKind::Agy, &base).unwrap();
        let replaced = catalog.root.join("antigravity-cli").join("conversations");
        super::POST_OPEN_SWAP.with(|slot| {
            *slot.borrow_mut() = Some((replaced.clone(), outside.clone()));
        });
        let scan = catalog.scan_with_stats();
        let sources = scan.result.expect("fingerprint scan");
        assert!(
            replaced.with_file_name("conversations.real").exists(),
            "post-open replacement did not run"
        );
        assert!(
            fs::symlink_metadata(&replaced)
                .expect("replacement path")
                .file_type()
                .is_symlink()
        );
        let kept = sources
            .iter()
            .find(|source| source.source_id == kept_id)
            .unwrap_or_else(|| panic!("original db missing: {sources:?}"));
        assert_eq!(
            kept.fingerprint.len, 4,
            "fingerprint followed the replacement: {kept:?}"
        );
        assert!(
            sources.iter().all(|source| {
                source.source_id != escaped_id && !source.path.starts_with(&outside)
            }),
            "outside db admitted: {sources:?}"
        );
        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    #[cfg(windows)]
    fn windows_path_is_reparse(path: &Path) -> bool {
        use std::os::windows::fs::MetadataExt;
        fs::symlink_metadata(path).is_ok_and(|meta| meta.file_attributes() & 0x400 != 0)
    }

    /// Same containment as the unix fingerprint test, using a junction when
    /// the runner cannot create a symlink.
    #[cfg(windows)]
    #[test]
    fn opened_conversations_fingerprint_ignores_replacement_junction() {
        let kept_id = "77777777-7777-4777-8777-777777777777";
        let escaped_id = "88888888-8888-4888-8888-888888888888";
        let nonce = std::process::id();
        let base = std::env::temp_dir().join(format!("aicx-fp-catalog-{nonce}"));
        let outside = std::env::temp_dir().join(format!("aicx-fp-outside-{nonce}"));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&outside);
        let conversations = base.join("antigravity-cli").join("conversations");
        fs::create_dir_all(&conversations).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(conversations.join(format!("{kept_id}.db")), b"kept").unwrap();
        fs::write(
            outside.join(format!("{kept_id}.db")),
            b"outside-database-body",
        )
        .unwrap();
        fs::write(outside.join(format!("{escaped_id}.db")), b"escaped").unwrap();
        struct ClearSwap;
        impl Drop for ClearSwap {
            fn drop(&mut self) {
                super::WINDOWS_POST_OPEN_SWAP.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _clear = ClearSwap;
        let catalog = SessionCatalog::new(AgentKind::Agy, &base).unwrap();
        let replaced = catalog.root.join("antigravity-cli").join("conversations");
        super::WINDOWS_POST_OPEN_SWAP.with(|slot| {
            *slot.borrow_mut() = Some(super::WindowsPostOpenSwap {
                directory: replaced.clone(),
                outside: outside.clone(),
            });
        });
        let scan = catalog.scan_with_stats();
        let sources = scan.result.expect("fingerprint scan");
        assert!(
            replaced.with_file_name("conversations.real").exists(),
            "post-open replacement did not run"
        );
        if windows_path_is_reparse(&replaced) {
            let kept = sources
                .iter()
                .find(|source| source.source_id == kept_id)
                .unwrap_or_else(|| panic!("original db missing: {sources:?}"));
            assert_eq!(
                kept.fingerprint.len, 4,
                "fingerprint followed the replacement: {kept:?}"
            );
            assert!(
                sources.iter().all(|source| {
                    source.source_id != escaped_id && !source.path.starts_with(&outside)
                }),
                "outside db admitted: {sources:?}"
            );
        }
        fs::remove_dir_all(&base).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }

    fn event(root: &Path) -> PathBuf {
        let path = root.join(ID).join("events.jsonl");
        fs::write(&path, format!("{{\"type\":\"session.start\",\"id\":\"event-id\",\"data\":{{\"sessionId\":\"{ID}\",\"context\":{{\"cwd\":\"/repo/current\"}}}}}}\n")).unwrap();
        path
    }

    #[test]
    fn copilot_catalog_admits_only_direct_conversation_events() {
        let root = root();
        let events = event(&root);
        let nested = root.join(ID).join("checkpoints").join(ID);
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("events.jsonl"), "{}\n").unwrap();
        fs::write(root.join(ID).join("tool.jsonl"), "{}\n").unwrap();
        let global = root.parent().unwrap().join("events.jsonl");
        fs::write(&global, "{}\n").unwrap();
        assert!(!is_copilot_source_file(&global));
        let scan = SessionCatalog::new(AgentKind::Copilot, &root)
            .unwrap()
            .scan_with_stats();
        let sources = scan.result.unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].path, events.canonicalize().unwrap());
        assert_eq!(sources[0].source_id, ID);
        assert_eq!(sources[0].logical_session_id.as_deref(), Some(ID));
        assert!(
            !sources[0]
                .filename_aliases
                .iter()
                .any(|alias| alias == "events" || alias == "events.jsonl")
        );
        assert_eq!(scan.stats.body_reads, 0);
        assert_eq!(scan.stats.files_opened, 1);
        assert_eq!(scan.stats.canonicalize_calls, 0);
        fs::remove_dir_all(root.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn copilot_directory_identity_resolves_exact_and_prefix_despite_logical_drift() {
        let root = root();
        let events = event(&root);
        fs::write(&events, "{\"type\":\"session.start\",\"id\":\"event-id\",\"data\":{\"sessionId\":\"logical-alias\"}}\n").unwrap();
        let catalog = SessionCatalog::new(AgentKind::Copilot, &root).unwrap();
        let exact = catalog.resolve(ID).unwrap();
        assert_eq!(exact.matched_by, MatchKind::ExactSourceId);
        assert_eq!(exact.source.source_id, ID);
        assert_eq!(
            catalog.resolve("12345678").unwrap().matched_by,
            MatchKind::UniquePrefix
        );
        assert_eq!(
            catalog.resolve("logical-alias").unwrap().matched_by,
            MatchKind::ExactLogicalId
        );
        assert!(matches!(
            catalog.resolve("events"),
            Err(CatalogError::Missing { .. })
        ));
        fs::remove_dir_all(root.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn copilot_optional_sidecar_falls_back_and_malformed_yaml_preserves_events() {
        let root = root();
        let events = event(&root);
        let sidecar = events.parent().unwrap().join("workspace.yaml");
        fs::write(&sidecar, "cwd: /repo/stale\nname: session title\nrepository: owner/repo\ncreated_at: '2026-06-01T12:00:00Z'\n").unwrap();
        let metadata = copilot_metadata(&events);
        assert_eq!(metadata.cwd.as_deref(), Some("/repo/current"));
        assert_eq!(metadata.repository.as_deref(), Some("owner/repo"));
        assert_eq!(metadata.title.as_deref(), Some("session title"));
        fs::write(&sidecar, "cwd: [unterminated\n").unwrap();
        let metadata = copilot_metadata(&events);
        assert_eq!(metadata.cwd.as_deref(), Some("/repo/current"));
        assert!(metadata.title.is_none());
        assert_eq!(
            SessionCatalog::new(AgentKind::Copilot, &root)
                .unwrap()
                .scan_with_stats()
                .result
                .unwrap()
                .len(),
            1
        );
        fs::remove_dir_all(root.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn copilot_bundle_fingerprint_observes_sidecar_edit_and_removal() {
        let root = root();
        let events = event(&root);
        let only_events = source_bundle_fingerprint(&events).unwrap();
        let sidecar = events.parent().unwrap().join("workspace.yaml");
        fs::write(&sidecar, "name: first\n").unwrap();
        let before = source_bundle_fingerprint(&events).unwrap();
        assert_ne!(before, only_events);
        fs::write(&sidecar, "name: other\n").unwrap();
        filetime::set_file_mtime(
            &sidecar,
            filetime::FileTime::from_unix_time(
                (before.modified_unix_nanos / 1_000_000_000) as i64 + 2,
                0,
            ),
        )
        .unwrap();
        let after = source_bundle_fingerprint(&events).unwrap();
        assert_eq!(before.len, after.len);
        assert_ne!(before, after);
        fs::remove_file(&sidecar).unwrap();
        assert_eq!(source_bundle_fingerprint(&events).unwrap(), only_events);
        fs::remove_dir_all(root.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn copilot_bundle_retains_sidecar_evidence_under_future_event_mtime() {
        let root = root();
        let events = event(&root);
        filetime::set_file_mtime(
            &events,
            filetime::FileTime::from_unix_time(2_000_000_000, 0),
        )
        .unwrap();
        let sidecar = events.parent().unwrap().join("workspace.yaml");
        fs::write(&sidecar, "name: first\n").unwrap();
        filetime::set_file_mtime(
            &sidecar,
            filetime::FileTime::from_unix_time(1_700_000_000, 0),
        )
        .unwrap();
        let before = source_bundle_fingerprint(&events).unwrap();
        fs::write(&sidecar, "name: other\n").unwrap();
        filetime::set_file_mtime(
            &sidecar,
            filetime::FileTime::from_unix_time(1_700_000_001, 0),
        )
        .unwrap();
        let after = source_bundle_fingerprint(&events).unwrap();
        assert_eq!(
            before.len, after.len,
            "size is the physical total, not an encoded hash"
        );
        assert_eq!(
            before.modified_unix_nanos, after.modified_unix_nanos,
            "recency remains the newest artifact timestamp"
        );
        assert_ne!(before.bundle_fingerprint, after.bundle_fingerprint);
        fs::write(&sidecar, "name: third\n").unwrap();
        filetime::set_file_mtime(
            &sidecar,
            filetime::FileTime::from_unix_time(1_700_000_001, 0),
        )
        .unwrap();
        let preserved_mtime = source_bundle_fingerprint(&events).unwrap();
        assert_eq!(after.len, preserved_mtime.len);
        assert_eq!(
            after.modified_unix_nanos,
            preserved_mtime.modified_unix_nanos
        );
        assert_ne!(
            after.bundle_fingerprint, preserved_mtime.bundle_fingerprint,
            "bounded workspace content hash also observes a preserved-mtime edit"
        );
        fs::remove_dir_all(root.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn physical_identity_detects_same_size_restored_mtime_and_atomic_replace() {
        let root = root();
        let events = event(&root);
        fs::write(&events, b"aaaa\n").unwrap();
        let before = source_bundle_fingerprint(&events).unwrap();
        let pinned_mtime =
            filetime::FileTime::from_last_modification_time(&fs::metadata(&events).unwrap());

        fs::write(&events, b"bbbb\n").unwrap();
        filetime::set_file_mtime(&events, pinned_mtime).unwrap();
        let rewritten = source_bundle_fingerprint(&events).unwrap();
        assert_eq!(before.len, rewritten.len);
        assert_eq!(before.modified_unix_nanos, rewritten.modified_unix_nanos);
        assert_ne!(
            before.physical_identity, rewritten.physical_identity,
            "same-size restored-mtime rewrite must move physical identity"
        );

        #[cfg(unix)]
        {
            let replacement = events.with_extension("replacement");
            fs::write(&replacement, b"bbbb\n").unwrap();
            filetime::set_file_mtime(&replacement, pinned_mtime).unwrap();
            fs::rename(&replacement, &events).unwrap();
            let replaced = source_bundle_fingerprint(&events).unwrap();
            assert_eq!(rewritten.len, replaced.len);
            assert_eq!(rewritten.modified_unix_nanos, replaced.modified_unix_nanos);
            assert_ne!(
                rewritten.physical_identity, replaced.physical_identity,
                "atomic replacement must move inode/ctime identity"
            );
        }

        fs::remove_dir_all(root.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn copilot_missing_selected_source_is_io_error_while_empty_root_is_empty() {
        let root = root();
        let events = event(&root);
        let catalog = SessionCatalog::new(AgentKind::Copilot, &root).unwrap();
        let mut stats = CatalogIoStats::default();
        let candidates = catalog.collect_candidate_paths(&mut stats).unwrap();
        fs::remove_file(events).unwrap();
        assert!(matches!(
            catalog.probe_candidates(&candidates, &mut stats),
            Err(CatalogError::Io { .. })
        ));
        assert!(catalog.scan_with_stats().result.unwrap().is_empty());
        fs::remove_dir_all(root.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn copilot_provider_roots_and_aliases_are_canonical() {
        for alias in [
            "copilot",
            "copilot-cli",
            "github-copilot",
            "github-copilot-cli",
        ] {
            assert_eq!(AgentKind::parse(alias), Some(AgentKind::Copilot));
        }
        assert_eq!(
            copilot_session_root_from(Path::new("/home/user"), None),
            PathBuf::from("/home/user/.copilot/session-state")
        );
        assert_eq!(
            copilot_session_root_from(Path::new("/home/user"), Some(std::ffi::OsStr::new(""))),
            PathBuf::from("/home/user/.copilot/session-state")
        );
        assert_eq!(
            copilot_session_root_from(
                Path::new("/home/user"),
                Some(std::ffi::OsStr::new("/custom/copilot-home"))
            ),
            PathBuf::from("/custom/copilot-home/session-state")
        );
        assert!(AgentKind::ALL.contains(&AgentKind::Copilot));
    }

    #[test]
    fn copilot_sdk_named_session_id_is_physical_identity_for_exact_and_prefix_lookup() {
        let root = root();
        let named = "user-123-task-456";
        let directory = root.join(named);
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("events.jsonl"),
            format!("{{\"type\":\"session.start\",\"data\":{{\"sessionId\":\"{named}\"}}}}\n"),
        )
        .unwrap();
        let catalog = SessionCatalog::new(AgentKind::Copilot, &root).unwrap();
        let exact = catalog.resolve(named).unwrap();
        assert_eq!(exact.source.source_id, named);
        assert_eq!(exact.matched_by, MatchKind::ExactSourceId);
        assert_eq!(catalog.resolve("user-123").unwrap().source.source_id, named);
        assert!(is_copilot_source_file(&directory.join("events.jsonl")));
        assert!(!is_copilot_source_file(
            &root.join("unsafe:id").join("events.jsonl")
        ));
        assert!(!is_copilot_source_file(
            &root.join(".hidden").join("events.jsonl")
        ));
        fs::remove_dir_all(root.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn permission_denied_message_gates_numeric_os_errors_by_platform() {
        assert!(is_permission_denied_message("Permission denied"));
        assert!(is_permission_denied_message("Operation not permitted"));
        assert!(is_permission_denied_message("Access is denied."));
        if cfg!(unix) {
            assert!(is_permission_denied_message("open failed (os error 1)"));
            assert!(is_permission_denied_message("open failed (os error 13)"));
            assert!(!is_permission_denied_message(
                "Input/output error (os error 5)"
            ));
        }
        if cfg!(windows) {
            assert!(is_permission_denied_message("open failed (os error 5)"));
            assert!(!is_permission_denied_message(
                "Incorrect function (os error 1)"
            ));
        }
    }
}
