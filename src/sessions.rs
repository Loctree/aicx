//! Session discovery surface for AICX.
//!
//! First-class enumeration of agent sessions on disk, so an agent standing in a
//! repository can ask "show me the relevant sessions for this repo" without
//! remembering session ids. This is the data core behind the `aicx sessions
//! list` / `aicx session show` CLI surface.
//!
//! Timestamp contract: every [`SessionInfo`] carries
//! ABSOLUTE time — `started_at` / `updated_at` are full `DateTime<Utc>`
//! (RFC3339 / ISO-8601 with offset on serialize), never a bare `HH:MM:SS`. When
//! a session exposes no parseable timestamp the record says so explicitly via
//! [`TemporalConfidence::None`] rather than silently presenting partial time as
//! truth.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde::Serialize;

/// True if `path`'s mtime is older than `after` — a cheap metadata-only
/// pre-filter (no file read) so a scan can skip ancient session files before
/// the expensive full parse. A missing/unreadable mtime is treated as "keep".
fn older_than(path: &Path, after: Option<SystemTime>) -> bool {
    let Some(after) = after else {
        return false;
    };
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|mtime| mtime < after)
        .unwrap_or(false)
}

/// True when `child` equals `parent` or sits strictly under it with `sep` as
/// the segment boundary right after the prefix. The boundary check is what
/// prevents `/a/repo-backup` from matching `/a/repo` (and the `-`-encoded
/// equivalent in the Claude project-dir space).
fn nests_under(child: &str, parent: &str, sep: char) -> bool {
    child
        .strip_prefix(parent)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(sep))
}

/// True when `here` and `repo` are the same path or one nests inside the other —
/// the "is this session relevant to my cwd?" test, shared by the pre-read dir
/// prune and the post-discovery [`select_sessions`] filter. Matching is on
/// whole path segments: after a shared prefix the next char must be `/` (or
/// the end), so `repo` never matches `repo-backup`.
fn cwd_nests(here: &str, repo: &str) -> bool {
    // Case-insensitive: macOS filesystems are case-insensitive, and the same repo
    // is recorded under mixed casing (e.g. `vetcoders` vs `Vetcoders`).
    let (here, repo) = (here.to_lowercase(), repo.to_lowercase());
    let (here, repo) = (here.trim_end_matches('/'), repo.trim_end_matches('/'));
    nests_under(here, repo, '/') || nests_under(repo, here, '/')
}

/// ENCODED-space variant of [`cwd_nests`] for [`Association::Inferred`]
/// sessions: the repo path was decoded from a Claude project dir name (every
/// `-` became `/`, lossy), so comparing decoded strings would mis-match real
/// hyphenated paths. Instead encode `here` the same way (`/` -> `-`) and nest
/// with `-` as the boundary, mirroring the pre-read dir prune.
fn cwd_nests_encoded(here: &str, repo: &str) -> bool {
    let here = here.trim_end_matches('/').replace('/', "-").to_lowercase();
    let repo = repo.trim_end_matches('/').replace('/', "-").to_lowercase();
    nests_under(&here, &repo, '-') || nests_under(&repo, &here, '-')
}

/// Cursor flavour of [`cwd_nests_encoded`]: both sides go through
/// [`encode_cursor_project_slug`] (every non-alphanumeric run → `-`), the
/// same projection the pre-read directory prune uses.
fn cwd_nests_cursor_encoded(here: &str, repo: &str) -> bool {
    let here = encode_cursor_project_slug(here);
    let repo = encode_cursor_project_slug(repo);
    nests_under(&here, &repo, '-') || nests_under(&repo, &here, '-')
}

/// How a session was associated with a project/repo: directly read from the
/// session's own `cwd`, or inferred from the on-disk directory encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Association {
    /// Repo/project came from the session's own recorded `cwd`.
    Exact,
    /// Repo/project was inferred (e.g. decoded from the directory name).
    Inferred,
    /// No repo/project association could be established.
    Unknown,
}

/// Whether the session exposed full absolute time, partial, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TemporalConfidence {
    /// At least one full `DateTime<Utc>` (date + year + time) was parsed.
    Full,
    /// Some time signal exists but is incomplete (no usable absolute stamp).
    Partial,
    /// No usable timestamp at all — recency cannot be judged.
    None,
}

/// A discovered agent session with absolute temporal metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_path: Option<String>,
    /// First message timestamp — absolute (RFC3339 on serialize).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// Last message timestamp — absolute.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    pub message_count: usize,
    pub user_message_count: usize,
    pub agent_message_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub source_path: PathBuf,
    pub association: Association,
    pub temporal_confidence: TemporalConfidence,
    /// Structural subagent provenance (e.g. `subagent:guardian` from Codex
    /// `session_meta.source.subagent`): the session's user prompts may be
    /// harness-generated wrappers rather than operator utterances.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_kind: Option<String>,
}

/// True when `.aicxignore` hides this session by its checkout path or source file path.
pub fn session_is_ignored(
    ignore: &crate::legacy_archive::RepoPathIgnoreMatcher,
    info: &SessionInfo,
) -> bool {
    let source_path = info.source_path.to_string_lossy();
    ignore.ignores_session(info.repo_path.as_deref(), Some(source_path.as_ref()))
}

/// Decode a Claude project directory name back into a cwd path.
///
/// Claude encodes the cwd by replacing `/` with `-`, e.g.
/// `-Users-user-Git-garden-builder`. The encoding is lossy (real hyphens
/// are indistinguishable from separators), so this is a best-effort INFERENCE,
/// not exact truth — callers mark the association as [`Association::Inferred`]
/// and any path comparison against such a decoded value must happen in the
/// ENCODED space (see [`cwd_nests_encoded`]), never on the decoded string. The
/// session's own `cwd` field, when present, is always preferred over this
/// decode.
fn decode_claude_project_dir(dir_name: &str) -> Option<String> {
    if !dir_name.starts_with('-') {
        return None;
    }
    Some(dir_name.replace('-', "/"))
}

/// Decode a Grok session-root segment.
///
/// Live Grok layout is `~/.grok/sessions/<percent-encoded-cwd>/<uuid>/…`
/// (`%2FVolumes%2F…`). Older fixtures and a few local trees still use the
/// Claude-style hyphen encoding. Both are inferences — callers mark
/// [`Association::Inferred`].
pub(crate) fn decode_percent_encoded_path(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        if bytes[cursor] == b'%'
            && cursor + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_nibble(bytes[cursor + 1]), hex_nibble(bytes[cursor + 2]))
        {
            decoded.push((high << 4) | low);
            cursor += 3;
        } else {
            decoded.push(bytes[cursor]);
            cursor += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn looks_like_absolute_path(value: &str) -> bool {
    value.starts_with('/') || value.contains(':')
}

/// Infer cwd from `…/sessions/<encoded-cwd>/<uuid>/chat_history.jsonl`.
pub(crate) fn infer_grok_cwd_from_path(path: &Path) -> Option<String> {
    let session_dir = path.parent()?;
    let encoded_dir = session_dir.parent()?;
    let under_sessions = encoded_dir
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        == Some("sessions");
    if !under_sessions {
        return None;
    }
    let encoded = encoded_dir.file_name()?.to_str()?;
    if encoded.contains('%') {
        let decoded = decode_percent_encoded_path(encoded);
        if looks_like_absolute_path(&decoded) {
            return Some(decoded);
        }
    }
    if encoded.starts_with('-') {
        return decode_claude_project_dir(encoded);
    }
    None
}

fn grok_dir_matches_cwd(encoded_dir_name: &str, want: &str) -> bool {
    if encoded_dir_name.contains('%') {
        let decoded = decode_percent_encoded_path(encoded_dir_name);
        return looks_like_absolute_path(&decoded) && cwd_nests(want, &decoded);
    }
    if encoded_dir_name.starts_with('-') {
        let want_enc = want.replace('/', "-").to_lowercase();
        let dir_lc = encoded_dir_name.to_lowercase();
        return nests_under(&dir_lc, &want_enc, '-') || nests_under(&want_enc, &dir_lc, '-');
    }
    encoded_dir_name.eq_ignore_ascii_case(want)
}

/// Derive a short project label (last path segment) from a cwd.
///
/// Splits on both separators: a recorded cwd is an OS-native path, so on Windows
/// it is `\`-separated (e.g. `C:\Users\user\Compass`) and a `/`-only split would
/// return the whole path as the "label" instead of the trailing segment.
fn project_label_from_cwd(cwd: &str) -> Option<String> {
    let path = Path::new(cwd);
    if let Some(label) = repo_label_from_disk(path) {
        return Some(label);
    }
    // Path-shape heuristics only apply to cwds that do not exist on this
    // host; an existing non-git directory keeps its own last segment even
    // when the path happens to contain a `worktrees` component.
    if !path.is_dir()
        && let Some(label) = worktree_layout_label(cwd)
    {
        return Some(label);
    }
    cwd.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .map(str::to_string)
}

fn looks_like_worktree_stamp(segment: &str) -> bool {
    segment.len() >= 4
        && segment
            .as_bytes()
            .get(..4)
            .is_some_and(|prefix| prefix.iter().all(u8::is_ascii_digit))
}

fn valid_worktree_slug_segment(segment: &str) -> bool {
    segment.len() >= 2
        && !looks_like_worktree_stamp(segment)
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Extract `(owner, repo)` from Vibecrafted worktree paths shaped
/// `…/.vibecrafted/worktrees/<owner>/<repo>/<YYYY_MMDD>/<task-dir>[/…]` or
/// `…/worktrees/<owner>/<repo>/<YYYY_MMDD>/<task-dir>[/…]`.
pub(crate) fn worktree_owner_repo(cwd: &str) -> Option<(String, String)> {
    let segments: Vec<&str> = cwd.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    let wt = segments
        .iter()
        .rposition(|s| s.eq_ignore_ascii_case("worktrees"))?;
    if wt + 3 < segments.len() {
        let owner = segments[wt + 1];
        let repo = segments[wt + 2];
        let stamp = segments[wt + 3];
        let under_vibecrafted = wt > 0 && segments[wt - 1].eq_ignore_ascii_case(".vibecrafted");
        if (looks_like_worktree_stamp(stamp) || under_vibecrafted)
            && valid_worktree_slug_segment(owner)
            && valid_worktree_slug_segment(repo)
        {
            return Some((owner.to_string(), repo.to_string()));
        }
    }
    None
}

/// Path-shape fallback for cwds that do not exist on this host (sessions
/// synced from another machine or pruned worktrees): recognizes both
/// `…/.vibecrafted/worktrees/<owner>/<repo>/<stamp>/<task-dir>` and the older
/// `…/<repo>/<stamp>/worktrees/<task-dir>` layout.
fn worktree_layout_label(cwd: &str) -> Option<String> {
    if let Some((_, repo)) = worktree_owner_repo(cwd) {
        return Some(repo);
    }
    let segments: Vec<&str> = cwd.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    let worktrees_at = segments.iter().rposition(|s| *s == "worktrees")?;
    segments[..worktrees_at]
        .iter()
        .rev()
        .find(|s| !s.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(|s| (*s).to_string())
}

/// Walk up from an existing cwd to the first `.git` entry. A `.git`
/// directory names the repo directly (a session cwd deep inside a repo used
/// to be labeled with the subdirectory name); a `.git` FILE is a linked
/// worktree marker whose `gitdir:` points into `<main>/.git/worktrees/<id>`
/// — the session belongs to `<main>`, not to the worktree directory.
/// Filesystem-only, bounded, no subprocess; `None` when the path does not
/// exist locally (lossy decoded paths fall back to the last segment).
fn repo_label_from_disk(start: &Path) -> Option<String> {
    if !start.is_dir() {
        return None;
    }
    let mut dir = start;
    for _ in 0..64 {
        let git = dir.join(".git");
        if git.is_dir() {
            return dir.file_name()?.to_str().map(str::to_string);
        }
        if git.is_file() {
            let content = fs::read_to_string(&git).ok()?;
            let gitdir_raw = content.strip_prefix("gitdir:")?.lines().next()?.trim();
            let gitdir = if Path::new(gitdir_raw).is_absolute() {
                PathBuf::from(gitdir_raw)
            } else {
                dir.join(gitdir_raw)
            };
            let main = gitdir
                .ancestors()
                .find(|a| a.file_name().is_some_and(|n| n == ".git"))
                .and_then(Path::parent)?;
            return main.file_name()?.to_str().map(str::to_string);
        }
        dir = dir.parent()?;
    }
    None
}

/// Discover Claude Code sessions under a `projects` root
/// (`~/.claude/projects`). Each `<encoded-cwd>/<session-id>.jsonl` becomes one
/// [`SessionInfo`]. Tolerant: unparseable lines are skipped, unreadable files
/// are omitted rather than aborting the scan.
pub fn discover_claude_sessions(
    projects_root: &Path,
    modified_after: Option<SystemTime>,
    cwd_filter: Option<&str>,
) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let Ok(dirs) = fs::read_dir(projects_root) else {
        return out;
    };
    for dir_entry in dirs.flatten() {
        let dir_path = dir_entry.path();
        if !dir_path.is_dir() {
            continue;
        }
        let dir_name = dir_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let decoded_cwd = decode_claude_project_dir(&dir_name);

        // Claude encodes the cwd in the project dir name, so a `--cwd` filter can
        // prune entire non-matching project dirs BEFORE reading any session file
        // — the key to a fast `--cwd` list over a large history. Match by
        // ENCODING the target ('/' -> '-') and comparing against the raw dir name,
        // NOT by decoding: the decode is lossy (a real hyphen like `vc-workspace`
        // is indistinguishable from a separator) and would mis-prune those paths.
        if let Some(want) = cwd_filter {
            // Lowercase: macOS is case-insensitive and the same repo appears under
            // mixed casing (`vetcoders` vs `Vetcoders`). The prefix match enforces
            // a `-` segment boundary (encoded separator) so `-a-repo` does not
            // keep `-a-repository`; an encoded subdir like `-a-repo-backup` stays
            // (it could be `/a/repo/backup` — conservative keep, the post-discovery
            // filter on the recorded cwd settles it).
            let want_enc = want.replace('/', "-").to_lowercase();
            let dir_lc = dir_name.to_lowercase();
            if !nests_under(&dir_lc, &want_enc, '-') && !nests_under(&want_enc, &dir_lc, '-') {
                continue;
            }
        }

        let Ok(files) = fs::read_dir(&dir_path) else {
            continue;
        };
        for file_entry in files.flatten() {
            let path = file_entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            if older_than(&path, modified_after) {
                continue;
            }
            match scan_claude_session_file(&path, decoded_cwd.as_deref()) {
                Some(info) => out.push(info),
                None => skipped += 1,
            }
        }
    }
    if skipped > 0 {
        eprintln!("aicx: sessions: skipped {skipped} unreadable file(s) (claude)");
    }
    out
}

/// Count a delivered user row once when the same parser used by continuity
/// retains human speech. Keep transport metadata out before parsing; the
/// adapter owns tool/result, injection and compaction classification.
fn claude_human_turn_text(
    value: &serde_json::Value,
    line: &str,
    session_id: &str,
) -> Option<String> {
    use aicx_parser::engine::{
        AgentKind, ParserEngine, SourceArtifact, SourceFraming, SourceHandle, TurnRole,
        ValidatedParse,
    };

    if value.get("isMeta").and_then(serde_json::Value::as_bool) == Some(true) {
        return None;
    }
    // Avoid feeding tool-result bodies through the engine a second time.
    // This is a transport-shape prefilter; it does not decide speech.
    let content = value.get("message")?.get("content")?;
    let has_text = content.as_str().is_some_and(|text| !text.trim().is_empty())
        || content.as_array().is_some_and(|blocks| {
            blocks.iter().any(|block| {
                block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                    && block
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
            })
        });
    if !has_text {
        return None;
    }
    let artifact = SourceArtifact::memory(
        "message.jsonl",
        // Individual rows need not repeat sessionId. Supply the file's
        // already-resolved identity as metadata, without changing the row.
        format!(
            "{{\"type\":\"summary\",\"sessionId\":{}}}\n{line}\n",
            serde_json::to_string(session_id).ok()?,
        )
        .into_bytes(),
        SourceFraming::JsonLines,
    )
    .ok()?;
    let source =
        SourceHandle::new(AgentKind::Claude, "session-count", None, vec![artifact]).ok()?;
    let ValidatedParse::Session(session) =
        ParserEngine::default().parse_registered(&source).ok()?
    else {
        return None;
    };
    session
        .model()
        .turns
        .iter()
        .find(|turn| turn.role == TurnRole::User)
        .map(|turn| turn.text.clone())
}

/// Parse a single Claude session `.jsonl` into a [`SessionInfo`].
fn scan_claude_session_file(path: &Path, decoded_cwd: Option<&str>) -> Option<SessionInfo> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let session_id = path.file_stem().and_then(|s| s.to_str())?.to_string();

    let mut started_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut message_count = 0usize;
    let mut user_message_count = 0usize;
    let mut agent_message_count = 0usize;
    let mut recorded_cwd: Option<String> = None;
    let mut title: Option<String> = None;
    // Set only after a line actually parses: a file holding nothing but garbage
    // has no time signal at all and must report TemporalConfidence::None, not
    // Partial.
    let mut saw_parsable_line = false;

    for line in reader.lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        saw_parsable_line = true;

        if recorded_cwd.is_none()
            && let Some(cwd) = value.get("cwd").and_then(|v| v.as_str())
            && !cwd.trim().is_empty()
        {
            recorded_cwd = Some(cwd.to_string());
        }

        if let Some(ts) = value
            .get("timestamp")
            .and_then(|v| v.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
        {
            started_at = Some(started_at.map_or(ts, |cur| cur.min(ts)));
            updated_at = Some(updated_at.map_or(ts, |cur| cur.max(ts)));
        }

        let role = value.get("type").and_then(|v| v.as_str()).or_else(|| {
            value
                .get("message")
                .and_then(|m| m.get("role"))
                .and_then(|v| v.as_str())
        });
        match role {
            Some("user") => {
                message_count += 1;
                if let Some(text) = claude_human_turn_text(&value, line, &session_id) {
                    user_message_count += 1;
                    if title.is_none() {
                        title = Some(short_title(&text));
                    }
                }
            }
            Some("assistant") => {
                message_count += 1;
                agent_message_count += 1;
            }
            _ => {}
        }
    }

    let (repo_path, association) = match (recorded_cwd, decoded_cwd) {
        (Some(cwd), _) => (Some(cwd), Association::Exact),
        (None, Some(decoded)) => (Some(decoded.to_string()), Association::Inferred),
        (None, None) => (None, Association::Unknown),
    };
    let project = repo_path.as_deref().and_then(project_label_from_cwd);

    let temporal_confidence = if started_at.is_some() {
        TemporalConfidence::Full
    } else if saw_parsable_line {
        TemporalConfidence::Partial
    } else {
        TemporalConfidence::None
    };

    Some(SessionInfo {
        session_id,
        agent: "claude".to_string(),
        project,
        repo_path,
        started_at,
        updated_at,
        message_count,
        user_message_count,
        agent_message_count,
        title,
        source_path: path.to_path_buf(),
        association,
        temporal_confidence,
        session_kind: None,
    })
}

/// Depth cap for the codex `YYYY/MM/DD` rollout walk: the real layout is 3
/// levels, 16 leaves generous headroom while still terminating on pathological
/// (e.g. cyclic-looking) trees.
const MAX_CODEX_SCAN_DEPTH: usize = 16;

/// Discover Codex CLI sessions under a sessions root (`~/.codex/sessions`),
/// which nests rollouts by date (`YYYY/MM/DD/rollout-*.jsonl`). Walks the tree
/// without following symlinks (the entry's own file type decides) and with a
/// [`MAX_CODEX_SCAN_DEPTH`] cap.
pub fn discover_codex_sessions(
    sessions_root: &Path,
    modified_after: Option<SystemTime>,
) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let mut stack = vec![(sessions_root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            // entry.file_type() reports the symlink itself (no follow), unlike
            // path.is_dir() which would traverse it.
            let Ok(file_type) = entry.file_type() else {
                skipped += 1;
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if depth < MAX_CODEX_SCAN_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if file_type.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                && !older_than(&path, modified_after)
            {
                match scan_codex_session_file(&path) {
                    Some(info) => out.push(info),
                    None => skipped += 1,
                }
            }
        }
    }
    if skipped > 0 {
        eprintln!("aicx: sessions: skipped {skipped} unreadable file(s) (codex)");
    }
    out
}

/// Parse a single Codex rollout `.jsonl` into a [`SessionInfo`]. Canonical id +
/// cwd come from the `session_meta` line; the conversation count uses only the
/// `response_item` message stream by role (developer/system/tool rows are not
/// conversation — consistent with the meta->SystemNote classification).
fn scan_codex_session_file(path: &Path) -> Option<SessionInfo> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut started_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut user_message_count = 0usize;
    let mut agent_message_count = 0usize;
    let mut title: Option<String> = None;
    let mut session_kind: Option<String> = None;
    // Set only after a line actually parses (see scan_claude_session_file): a
    // garbage-only file reports TemporalConfidence::None, not Partial.
    let mut saw_parsable_line = false;

    for line in reader.lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        saw_parsable_line = true;

        if let Some(ts) = v
            .get("timestamp")
            .and_then(|t| t.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
        {
            started_at = Some(started_at.map_or(ts, |c| c.min(ts)));
            updated_at = Some(updated_at.map_or(ts, |c| c.max(ts)));
        }

        let typ = v.get("type").and_then(|t| t.as_str());
        let payload = v.get("payload");
        if typ == Some("session_meta") {
            if session_id.is_none() {
                session_id = payload
                    .and_then(|p| p.get("id"))
                    .and_then(|i| i.as_str())
                    .map(String::from);
            }
            if cwd.is_none() {
                cwd = payload
                    .and_then(|p| p.get("cwd"))
                    .and_then(|c| c.as_str())
                    .map(String::from);
            }
            if session_kind.is_none() {
                session_kind = codex_subagent_session_kind(payload);
            }
            continue;
        }
        if typ == Some("response_item")
            && payload.and_then(|p| p.get("type")).and_then(|t| t.as_str()) == Some("message")
        {
            match payload.and_then(|p| p.get("role")).and_then(|r| r.as_str()) {
                Some("user") => {
                    user_message_count += 1;
                    if title.is_none() {
                        title = codex_message_text(payload).map(|t| short_title(&t));
                    }
                }
                Some("assistant") => agent_message_count += 1,
                _ => {}
            }
        }
    }

    let session_id = session_id.unwrap_or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string()
    });
    let project = cwd.as_deref().and_then(project_label_from_cwd);
    let (repo_path, association) = match cwd {
        Some(c) => (Some(c), Association::Exact),
        None => (None, Association::Unknown),
    };
    let temporal_confidence = if started_at.is_some() {
        TemporalConfidence::Full
    } else if saw_parsable_line {
        TemporalConfidence::Partial
    } else {
        TemporalConfidence::None
    };

    Some(SessionInfo {
        session_id,
        agent: "codex".to_string(),
        project,
        repo_path,
        started_at,
        updated_at,
        message_count: user_message_count + agent_message_count,
        user_message_count,
        agent_message_count,
        title,
        source_path: path.to_path_buf(),
        association,
        temporal_confidence,
        session_kind,
    })
}

/// Subagent provenance from Codex `session_meta.payload.source.subagent`
/// (e.g. `{"other": "guardian"}`): the structural marker that the session's
/// user prompts may be harness-generated wrappers, not operator utterances.
pub(crate) fn codex_subagent_session_kind(payload: Option<&serde_json::Value>) -> Option<String> {
    let subagent = payload?.get("source")?.get("subagent")?;
    match subagent {
        serde_json::Value::String(name) => Some(format!("subagent:{name}")),
        serde_json::Value::Object(map) => map
            .get("other")
            .and_then(serde_json::Value::as_str)
            .map(|name| format!("subagent:{name}"))
            .or_else(|| Some("subagent".to_string())),
        _ => Some("subagent".to_string()),
    }
}

/// Guardian/approval-assessor provenance: the session is control-plane
/// machinery (wrapper prompts in, verdicts out) — meaningful audit evidence,
/// but never operator project-intent. Generic subagents do real work and are
/// NOT covered by this predicate.
///
/// Gated to `app`: every call site lives in the app-only intents/catalog
/// pipeline, so the slim loctree-consumer profile would flag it as dead.
#[cfg(feature = "app")]
pub(crate) fn is_guardian_session_kind(session_kind: Option<&str>) -> bool {
    // Exact value, never a prefix: `subagent:guardian-helper` (or any future
    // `subagent:guardian*` nickname) is an ordinary subagent doing real work.
    // Silently removing those from project intents would lose operator
    // evidence, which is the opposite of what this predicate is for.
    session_kind == Some(GUARDIAN_SESSION_KIND)
}

/// The one canonical guardian provenance value, as written by
/// `codex_subagent_session_kind` for `source.subagent = {"other":"guardian"}`.
#[cfg(feature = "app")]
pub(crate) const GUARDIAN_SESSION_KIND: &str = "subagent:guardian";

/// Light provenance probe for the catalog hot path: read only until a
/// `session_meta` record names a kind (bounded) instead of scanning the
/// rollout.
///
/// Bounded in BYTES as well as records. A rollout may open with a malformed or
/// oversized record — the same shape `parse_large_codex_signal` exists for —
/// and `BufRead::lines()` would allocate all of it before any record limit
/// applied, turning a probe the catalog runs per session into hundreds of
/// megabytes. An over-cap record cannot be a `session_meta` header worth
/// parsing, so it is drained rather than reassembled.
///
/// The drain stays inside the cap: the reader itself is `take(MAX_HEADER_BYTES)`,
/// exactly as `session_catalog::probe_candidate` reads the header. An over-cap
/// record within the header is drained and the probe reads on; one larger than
/// the header ends it, for the catalog and the probe alike. Draining past the
/// cap made this read unbounded — any record size, times the record count —
/// on every Codex source the catalog touches, and an ordinary session never
/// stops early. Provenance past the header is read by the full discovery scan
/// of `aicx catalog rebuild`, which stores it in the column every lane reads
/// before probing.
///
/// The bounds are the catalog's own header bounds, never tighter: the catalog
/// reads a session's identity from the same header, and a probe that gave up
/// earlier would catalog a guardian whose identity it found as an ordinary
/// session.
#[cfg(feature = "app")]
pub(crate) fn codex_session_kind_from_source(path: &Path) -> Option<String> {
    codex_session_metadata_from_source(path)?.session_kind
}

/// Recorded root metadata only. Later logical identities cannot donate their
/// cwd to the first session; subagent provenance retains its existing probe.
#[cfg(feature = "app")]
#[derive(Default)]
pub(crate) struct CodexSessionMetadata {
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub date: Option<String>,
    pub session_kind: Option<String>,
    pub origin: crate::timeline::MessageOrigin,
}

/// How a rollout was started. `codex exec` runs one prompt from a command
/// line, and most of those prompts were written by a script or an agent.
#[cfg(feature = "app")]
fn codex_message_origin(payload: Option<&serde_json::Value>) -> crate::timeline::MessageOrigin {
    use crate::timeline::MessageOrigin;
    let text = |key| {
        payload
            .and_then(|payload| payload.get(key))
            .and_then(serde_json::Value::as_str)
    };
    if codex_subagent_session_kind(payload).is_some()
        || matches!(
            text("thread_source"),
            Some("subagent" | "automation" | "agent_created_thread" | "guardian_review")
        )
    {
        MessageOrigin::Program
    } else if text("source") == Some("exec") {
        MessageOrigin::Unattended
    } else if text("source").is_some() {
        MessageOrigin::Person
    } else {
        MessageOrigin::Unstated
    }
}

#[cfg(feature = "app")]
pub(crate) fn codex_session_metadata_from_source(path: &Path) -> Option<CodexSessionMetadata> {
    use crate::session_catalog::{MAX_HEADER_BYTES, MAX_HEADER_LINES};
    use std::io::Read;

    let file = fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file.take(MAX_HEADER_BYTES as u64));
    let mut metadata = CodexSessionMetadata::default();
    for _ in 0..MAX_HEADER_LINES {
        let Some(line) = aicx_parser::sanitize::read_line_capped(
            &mut reader,
            crate::session_catalog::MAX_HEADER_LINE_BYTES,
        )
        .ok()?
        else {
            break;
        };
        if line.exceeded {
            continue;
        }
        let text = line.line.trim();
        if text.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            continue;
        };
        // The first `session_meta` need not carry the provenance: the catalog
        // scanner keeps reading later ones until a kind appears, and a probe
        // that stopped at the first would call that guardian ordinary.
        if value.get("type").and_then(|t| t.as_str()) != Some("session_meta") {
            continue;
        }
        let payload = value.get("payload");
        if metadata.session_kind.is_none() {
            metadata.session_kind = codex_subagent_session_kind(payload);
        }
        if metadata.origin == Default::default() {
            metadata.origin = codex_message_origin(payload);
        }
        let id = payload
            .and_then(|payload| payload.get("id"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());
        if metadata.session_id.is_none() {
            metadata.session_id = id.map(str::to_owned);
        }
        if let Some(id) = id
            && metadata
                .session_id
                .as_deref()
                .is_some_and(|root| root.eq_ignore_ascii_case(id))
        {
            if metadata.cwd.is_none() {
                // A recorded cwd is absolute by its spelling, not by this host:
                // `/repo` from a Mac stays a cwd when read on Windows, and
                // `C:\repo` from Windows stays one when read on a Mac.
                metadata.cwd = payload
                    .and_then(|payload| payload.get("cwd"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|cwd| aicx_parser::engine::absolute_anywhere(cwd))
                    .map(str::to_owned);
            }
            if metadata.date.is_none() {
                metadata.date = value
                    .get("timestamp")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|timestamp| DateTime::parse_from_rfc3339(timestamp).ok())
                    .map(|timestamp| timestamp.with_timezone(&Utc).format("%Y-%m-%d").to_string());
            }
        }
    }
    Some(metadata)
}

/// Resolve a session's structural provenance at the point where its source is
/// actually opened.
///
/// The catalog column is a cache, not the authority. The hot-window refresh
/// (`scan_hot_window_skipping`) never revisits a source whose fingerprint is
/// unchanged, so rows cataloged before the column existed keep `None`
/// forever — and no number of `aicx index` runs backfills them, because the
/// index reads the same column. Every lane that opens a Codex rollout can
/// establish the truth itself with one bounded header read, which costs a
/// fraction of the full parse that follows it. `aicx catalog rebuild` is what
/// refreshes the stored column.
#[cfg(feature = "app")]
pub(crate) fn resolve_session_kind(
    agent: &str,
    cataloged: Option<&str>,
    source_path: &Path,
) -> Option<String> {
    if let Some(kind) = cataloged.map(str::to_owned) {
        return Some(kind);
    }
    if agent != "codex" {
        return None;
    }
    codex_session_kind_from_source(source_path)
}

/// Discover Grok sessions under `~/.grok/sessions`.
///
/// Live layout is `…/sessions/<percent-encoded-cwd>/<uuid>/chat_history.jsonl`.
/// Only `chat_history.jsonl` is a session — sibling `events.jsonl` /
/// `updates.jsonl` / `rewind_points.jsonl` are not. The Codex rollout scanner
/// is the wrong reader here: Grok writes `type=user|assistant` lines without
/// `session_meta.cwd`, so a Codex pass leaves `repo_path` empty and `--cwd`
/// / `-p /repo` drop every live Grok session.
pub fn discover_grok_sessions(
    sessions_root: &Path,
    modified_after: Option<SystemTime>,
    cwd_filter: Option<&str>,
) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let mut stack = vec![(sessions_root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let Ok(file_type) = entry.file_type() else {
                skipped += 1;
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if depth < MAX_CODEX_SCAN_DEPTH {
                    if let Some(want) = cwd_filter {
                        let dir_name = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or_default();
                        let parent_is_sessions = path
                            .parent()
                            .and_then(|parent| parent.file_name())
                            .and_then(|name| name.to_str())
                            == Some("sessions");
                        if parent_is_sessions && !grok_dir_matches_cwd(dir_name, want) {
                            continue;
                        }
                    }
                    stack.push((path, depth + 1));
                }
            } else if file_type.is_file()
                && path.file_name().and_then(|name| name.to_str()) == Some("chat_history.jsonl")
                && !older_than(&path, modified_after)
            {
                match scan_grok_session_file(&path) {
                    Some(info) => out.push(info),
                    None => skipped += 1,
                }
            }
        }
    }
    if skipped > 0 {
        eprintln!("aicx: sessions: skipped {skipped} unreadable file(s) (grok)");
    }
    out
}

fn scan_grok_session_file(path: &Path) -> Option<SessionInfo> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let session_id = grok_parent_uuid(path).unwrap_or_else(|| {
        path.file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_string()
    });

    let mut started_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut user_message_count = 0usize;
    let mut agent_message_count = 0usize;
    let mut title: Option<String> = None;
    let mut saw_parsable_line = false;
    let mut saw_json_timestamp = false;

    for line in reader.lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        saw_parsable_line = true;

        if let Some(ts) = value
            .get("timestamp")
            .and_then(|item| item.as_str())
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|dt| dt.with_timezone(&Utc))
        {
            saw_json_timestamp = true;
            started_at = Some(started_at.map_or(ts, |cur| cur.min(ts)));
            updated_at = Some(updated_at.map_or(ts, |cur| cur.max(ts)));
        }

        match value.get("type").and_then(|item| item.as_str()) {
            Some("user") => {
                user_message_count += 1;
                if title.is_none()
                    && let Some(text) = grok_message_text(Some(&value))
                    && !text.trim().is_empty()
                    && !text.contains("<system-reminder>")
                {
                    title = Some(short_title(&text));
                }
            }
            Some("assistant") => agent_message_count += 1,
            _ => {}
        }
    }

    if started_at.is_none()
        && let Some(mtime) = file_mtime_utc(path)
    {
        started_at = Some(mtime);
        updated_at = Some(mtime);
    }

    let inferred_cwd = infer_grok_cwd_from_path(path);
    let (repo_path, association) = match inferred_cwd {
        Some(cwd) => (Some(cwd), Association::Inferred),
        None => (None, Association::Unknown),
    };
    let project = repo_path.as_deref().and_then(project_label_from_cwd);
    let temporal_confidence = if saw_json_timestamp {
        TemporalConfidence::Full
    } else if started_at.is_some() || saw_parsable_line {
        TemporalConfidence::Partial
    } else {
        TemporalConfidence::None
    };

    Some(SessionInfo {
        session_id,
        agent: "grok".to_string(),
        project,
        repo_path,
        started_at,
        updated_at,
        message_count: user_message_count + agent_message_count,
        user_message_count,
        agent_message_count,
        title,
        source_path: path.to_path_buf(),
        association,
        temporal_confidence,
        session_kind: None,
    })
}

fn grok_message_text(payload: Option<&serde_json::Value>) -> Option<String> {
    let content = payload?.get("content")?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    content.as_array()?.iter().find_map(|part| {
        part.get("text")
            .and_then(|item| item.as_str())
            .filter(|text| !text.trim().is_empty())
            .map(String::from)
    })
}

fn file_mtime_utc(path: &Path) -> Option<DateTime<Utc>> {
    let mtime = fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Utc>::from(mtime))
}

fn grok_parent_uuid(path: &Path) -> Option<String> {
    if path.file_name().and_then(|name| name.to_str()) != Some("chat_history.jsonl") {
        return None;
    }
    let parent = path.parent()?.file_name()?.to_str()?;
    if parent.len() == 36
        && parent.as_bytes().iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        Some(parent.to_ascii_lowercase())
    } else {
        None
    }
}

/// Best-effort text of a codex message payload (`content` can be a string or an
/// array of `{text}` / `{input_text}` parts).
fn codex_message_text(payload: Option<&serde_json::Value>) -> Option<String> {
    let content = payload?.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    content.as_array()?.iter().find_map(|part| {
        part.get("text")
            .and_then(|t| t.as_str())
            .filter(|t| !t.trim().is_empty())
            .map(String::from)
    })
}

/// Discover Gemini CLI sessions under a tmp root (`~/.gemini/tmp`). Each project
/// lives in `<tmp>/<project-or-hash>/chats/session-*.json` as a single whole-file
/// JSON document with `sessionId`, `startTime`, `lastUpdated`, and `messages[]`.
/// Gemini records no cwd — only a project hash — so the repo association is the
/// directory name (the project basename) when it is not an opaque hash.
pub fn discover_gemini_sessions(
    tmp_root: &Path,
    modified_after: Option<SystemTime>,
    cwd_filter: Option<&str>,
) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let Ok(dirs) = fs::read_dir(tmp_root) else {
        return out;
    };
    // Gemini has no cwd, only the project basename == the dir name; match --cwd
    // against the current dir's last path segment.
    let want_base = cwd_filter
        .and_then(project_label_from_cwd)
        .map(|s| s.to_lowercase());
    for dir_entry in dirs.flatten() {
        let proj_dir = dir_entry.path();
        if !proj_dir.is_dir() {
            continue;
        }
        let dir_name = proj_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        if let Some(want) = &want_base
            && dir_name.to_lowercase() != *want
        {
            continue;
        }
        let chats = proj_dir.join("chats");
        let Ok(files) = fs::read_dir(&chats) else {
            continue;
        };
        for file_entry in files.flatten() {
            let path = file_entry.path();
            let ext = path.extension().and_then(|e| e.to_str());
            if (ext != Some("json") && ext != Some("jsonl")) || older_than(&path, modified_after) {
                continue;
            }
            match scan_gemini_session_file(&path, &dir_name) {
                Some(info) => out.push(info),
                None => skipped += 1,
            }
        }
    }
    if skipped > 0 {
        eprintln!("aicx: sessions: skipped {skipped} unreadable file(s) (gemini)");
    }
    out
}

/// Parse a single Gemini whole-file session JSON into a [`SessionInfo`].
fn scan_gemini_session_file(path: &Path, dir_name: &str) -> Option<SessionInfo> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let v: serde_json::Value = serde_json::from_reader(reader).ok()?;

    let session_id = v
        .get("sessionId")
        .and_then(|s| s.as_str())
        .map(String::from)
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string()
        });
    let parse_ts = |key: &str| {
        v.get(key)
            .and_then(|s| s.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
    };
    let started_at = parse_ts("startTime");
    let updated_at = parse_ts("lastUpdated").or(started_at);

    let mut user_message_count = 0usize;
    let mut agent_message_count = 0usize;
    let mut title = None;
    // Partial-time signal: a per-message timestamp exists even though the
    // header times are missing.
    let mut messages_have_time = false;
    if let Some(msgs) = v.get("messages").and_then(|m| m.as_array()) {
        for m in msgs {
            if !messages_have_time
                && m.get("timestamp")
                    .and_then(|t| t.as_str())
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .is_some()
            {
                messages_have_time = true;
            }
            match m.get("type").and_then(|t| t.as_str()) {
                Some("user") => {
                    user_message_count += 1;
                    if title.is_none()
                        && let Some(t) = m
                            .get("content")
                            .and_then(|c| c.as_str())
                            .filter(|t| !t.trim().is_empty())
                    {
                        title = Some(short_title(t));
                    }
                }
                Some("gemini") | Some("model") | Some("assistant") => agent_message_count += 1,
                _ => {}
            }
        }
    }

    let is_hash = dir_name.len() == 64 && dir_name.chars().all(|c| c.is_ascii_hexdigit());
    let project = if is_hash || dir_name.is_empty() {
        None
    } else {
        Some(dir_name.to_string())
    };
    let association = if project.is_some() {
        Association::Inferred
    } else {
        Association::Unknown
    };
    // Consistent with claude/codex: no startTime, no lastUpdated and no
    // per-message time means NO time signal at all -> None, never Partial.
    let temporal_confidence = if started_at.is_some() {
        TemporalConfidence::Full
    } else if updated_at.is_some() || messages_have_time {
        TemporalConfidence::Partial
    } else {
        TemporalConfidence::None
    };

    Some(SessionInfo {
        session_id,
        agent: "gemini".to_string(),
        project,
        // Gemini records only a project hash, never the cwd.
        repo_path: None,
        started_at,
        updated_at,
        message_count: user_message_count + agent_message_count,
        user_message_count,
        agent_message_count,
        title,
        source_path: path.to_path_buf(),
        association,
        temporal_confidence,
        session_kind: None,
    })
}

/// Junie session directory prefix (`~/.junie/sessions/session-*`). Mirrors
/// `JUNIE_SESSION_DIR_PREFIX` in `sources/providers/junie.rs` (private to the
/// extractor) — keep the two in sync.
const JUNIE_SESSION_DIR_PREFIX: &str = "session-";

/// Junie events log filename inside a session directory.
const JUNIE_EVENTS_FILENAME: &str = "events.jsonl";

/// Parse Junie's compact `YYMMDD` + `HHMMSS` timestamp pair (used in session
/// dir names `session-260408-214715-abcd` and request ids
/// `prompt-260408-214823-br8l`). Mirrors `parse_compact_junie_timestamp` in
/// `sources/providers/junie.rs` (private to the extractor) — keep in sync.
/// Junie writes these as UTC wall-clock, consistent with the extractor.
fn parse_compact_junie_timestamp(compact_date: &str, compact_time: &str) -> Option<DateTime<Utc>> {
    if compact_date.len() != 6 || compact_time.len() != 6 {
        return None;
    }
    // Byte-index slicing below is only UTF-8-safe for ASCII.
    if !compact_date.is_ascii() || !compact_time.is_ascii() {
        return None;
    }
    let year = 2000 + compact_date[0..2].parse::<i32>().ok()?;
    let month = compact_date[2..4].parse::<u32>().ok()?;
    let day = compact_date[4..6].parse::<u32>().ok()?;
    let hour = compact_time[0..2].parse::<u32>().ok()?;
    let minute = compact_time[2..4].parse::<u32>().ok()?;
    let second = compact_time[4..6].parse::<u32>().ok()?;
    let naive =
        chrono::NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, second)?;
    Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc))
}

/// Parse a compact timestamp out of a `<prefix>-YYMMDD-HHMMSS[-suffix]` string
/// (Junie session-dir suffix or `prompt-*` request id).
fn parse_junie_compact_pair(s: &str) -> Option<DateTime<Utc>> {
    let mut parts = s.split('-');
    let compact_date = parts.next()?;
    let compact_time = parts.next()?;
    parse_compact_junie_timestamp(compact_date, compact_time)
}

/// Discover Junie sessions under a sessions root (`~/.junie/sessions`). Each
/// session is `session-<YYMMDD>-<HHMMSS>-<suffix>/events.jsonl`; the session
/// id is the directory name minus the `session-` prefix — the same id
/// `aicx extract junie ...` reports. Absolute time comes from the compact
/// timestamps Junie embeds in the dir name and in `prompt-*` request ids
/// (events carry no per-line RFC3339 stamp). Tolerant: unreadable files are
/// counted and skipped, never abort the scan.
pub fn discover_junie_sessions(
    sessions_root: &Path,
    modified_after: Option<SystemTime>,
) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let Ok(dirs) = fs::read_dir(sessions_root) else {
        return out;
    };
    for dir_entry in dirs.flatten() {
        let dir_path = dir_entry.path();
        if !dir_path.is_dir() {
            continue;
        }
        let Some(session_id) = dir_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(JUNIE_SESSION_DIR_PREFIX))
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let events = dir_path.join(JUNIE_EVENTS_FILENAME);
        if !events.is_file() || older_than(&events, modified_after) {
            continue;
        }
        match scan_junie_session_file(&events, session_id) {
            Some(info) => out.push(info),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        eprintln!("aicx: sessions: skipped {skipped} unreadable file(s) (junie)");
    }
    out
}

/// Parse a single Junie `events.jsonl` into a [`SessionInfo`].
///
/// Event shapes (same contract the extractor in
/// `sources/providers/junie.rs` consumes):
/// - `{"kind":"UserPromptEvent","requestId":"prompt-YYMMDD-HHMMSS-..","prompt":..}`
///   — a user message; prompts carrying `PlanAttachment` /
///   `ContinueTaskAttachment` are harness meta, not operator messages.
/// - `{"kind":"UserResponseEvent","prompt":..}` — a user choice/reply.
/// - `{"kind":"SessionA2uxEvent","event":{"agentEvent":{"kind":..}}}` —
///   nested agent events; `ResultBlockUpdatedEvent` is the agent reply
///   surface (deduped per stepId like the extractor),
///   `CurrentDirectoryUpdatedEvent` carries the recorded cwd.
fn scan_junie_session_file(path: &Path, session_id: &str) -> Option<SessionInfo> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);

    // Anchor: the session dir name embeds the start time.
    let anchor = parse_junie_compact_pair(session_id);
    let mut started_at: Option<DateTime<Utc>> = anchor;
    let mut updated_at: Option<DateTime<Utc>> = anchor;
    let mut user_message_count = 0usize;
    let mut agent_message_count = 0usize;
    let mut title: Option<String> = None;
    let mut recorded_cwd: Option<String> = None;
    // Garbage-only files report TemporalConfidence::None (consistent with
    // claude/codex) — unless the dir-name anchor already gave absolute time.
    let mut saw_parsable_line = false;
    // Junie streams ResultBlockUpdatedEvent snapshots (repeats per stepId);
    // count a reply only when the rendered text changes, like the extractor.
    let mut last_result_render: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    for line in reader.lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        saw_parsable_line = true;

        match v.get("kind").and_then(|k| k.as_str()) {
            Some("UserPromptEvent") => {
                let prompt = v
                    .get("prompt")
                    .and_then(|p| p.as_str())
                    .map(str::trim)
                    .filter(|t| !t.is_empty());
                if let Some(ts) = v
                    .get("requestId")
                    .and_then(|r| r.as_str())
                    .and_then(|r| r.strip_prefix("prompt-"))
                    .and_then(parse_junie_compact_pair)
                {
                    started_at = Some(started_at.map_or(ts, |c| c.min(ts)));
                    updated_at = Some(updated_at.map_or(ts, |c| c.max(ts)));
                }
                // Plan/continue attachments are injected harness meta, not an
                // operator message — same rule as the extractor's SystemNote.
                let is_meta = v
                    .get("customAttachments")
                    .and_then(|a| a.as_array())
                    .is_some_and(|attachments| {
                        attachments.iter().any(|attachment| {
                            matches!(
                                attachment.get("kind").and_then(|k| k.as_str()),
                                Some("PlanAttachment" | "ContinueTaskAttachment")
                            )
                        })
                    });
                if !is_meta && let Some(text) = prompt {
                    user_message_count += 1;
                    if title.is_none() {
                        title = Some(short_title(text));
                    }
                }
            }
            Some("UserResponseEvent") => {
                if v.get("prompt")
                    .and_then(|p| p.as_str())
                    .is_some_and(|t| !t.trim().is_empty())
                {
                    user_message_count += 1;
                }
            }
            _ => {
                let Some(agent_event) = v.get("event").and_then(|e| e.get("agentEvent")) else {
                    continue;
                };
                match agent_event.get("kind").and_then(|k| k.as_str()) {
                    Some("CurrentDirectoryUpdatedEvent") => {
                        if recorded_cwd.is_none()
                            && let Some(cwd) = agent_event
                                .get("currentDirectory")
                                .and_then(|c| c.as_str())
                                .map(str::trim)
                                .filter(|c| !c.is_empty())
                        {
                            recorded_cwd = Some(cwd.to_string());
                        }
                    }
                    Some("ResultBlockUpdatedEvent") => {
                        let Some(result) = agent_event
                            .get("result")
                            .and_then(|r| r.as_str())
                            .map(str::trim)
                            .filter(|r| !r.is_empty())
                        else {
                            continue;
                        };
                        let step_id = agent_event
                            .get("stepId")
                            .and_then(|s| s.as_str())
                            .unwrap_or("(no-step)")
                            .to_string();
                        if last_result_render
                            .get(&step_id)
                            .is_some_and(|prev| prev == result)
                        {
                            continue;
                        }
                        last_result_render.insert(step_id, result.to_string());
                        agent_message_count += 1;
                    }
                    _ => {}
                }
            }
        }
    }

    let project = recorded_cwd.as_deref().and_then(project_label_from_cwd);
    let (repo_path, association) = match recorded_cwd {
        Some(c) => (Some(c), Association::Exact),
        None => (None, Association::Unknown),
    };
    // Full when the dir name or a request id yielded an absolute stamp;
    // Partial when the file parsed but exposed no time signal; None for
    // garbage-only content (consistent with claude/codex/gemini).
    let temporal_confidence = if started_at.is_some() {
        TemporalConfidence::Full
    } else if saw_parsable_line {
        TemporalConfidence::Partial
    } else {
        TemporalConfidence::None
    };

    Some(SessionInfo {
        session_id: session_id.to_string(),
        agent: "junie".to_string(),
        project,
        repo_path,
        started_at,
        updated_at,
        message_count: user_message_count + agent_message_count,
        user_message_count,
        agent_message_count,
        title,
        source_path: path.to_path_buf(),
        association,
        temporal_confidence,
        session_kind: None,
    })
}

/// Discover GitHub Copilot CLI's event bundles. The session catalog owns
/// admission and identity; workspace.yaml is optional metadata, never a
/// second session source. Source I/O failures are reported instead of being
/// silently presented as a host with no sessions.
pub fn discover_copilot_sessions(
    sessions_root: &Path,
    modified_after: Option<SystemTime>,
    cwd_filter: Option<&str>,
) -> Vec<SessionInfo> {
    use crate::session_catalog::{AgentKind, SessionCatalog};
    match sessions_root.try_exists() {
        Ok(false) => return Vec::new(),
        Ok(true) => {}
        Err(error) => {
            eprintln!(
                "aicx: sessions: cannot inspect copilot root {}: {error}",
                sessions_root.display()
            );
            return Vec::new();
        }
    }
    let sources = match SessionCatalog::new(AgentKind::Copilot, sessions_root)
        .and_then(|catalog| catalog.scan_with_stats().result)
    {
        Ok(sources) => sources,
        Err(error) => {
            eprintln!("aicx: sessions: copilot source discovery failed: {error}");
            return Vec::new();
        }
    };
    let cutoff = modified_after
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    let mut out = Vec::new();
    for source in sources {
        if cutoff.is_some_and(|cutoff| source.fingerprint.modified_unix_nanos < cutoff) {
            continue;
        }
        match scan_copilot_session_file(&source.path, &source.source_id) {
            Some(info)
                if cwd_filter.is_none_or(|want| {
                    info.repo_path
                        .as_deref()
                        .is_some_and(|cwd| cwd_nests(want, cwd))
                }) =>
            {
                out.push(info)
            }
            Some(_) => {}
            None => eprintln!(
                "aicx: sessions: unreadable copilot source {}",
                source.path.display()
            ),
        }
    }
    out
}

pub(crate) fn scan_copilot_session_file(path: &Path, session_id: &str) -> Option<SessionInfo> {
    let file = crate::sanitize::open_file_validated(path).ok()?;
    let mut metadata = crate::session_catalog::copilot_metadata(path);
    let parse_timestamp = |raw: &str| {
        DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|time| time.with_timezone(&Utc))
    };
    let mut started_at = metadata.created_at.as_deref().and_then(parse_timestamp);
    let mut updated_at = metadata
        .updated_at
        .as_deref()
        .and_then(parse_timestamp)
        .or(started_at);
    let mut reader = BufReader::new(file);
    let mut user_message_count = 0usize;
    let mut agent_message_count = 0usize;
    let mut title = metadata.title;
    let mut saw_parsable_line = false;
    while let Some(line) =
        crate::sanitize::read_line_capped(&mut reader, crate::extraction::MAX_LINE_BYTES).ok()?
    {
        if line.exceeded {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.line.trim()) else {
            continue;
        };
        saw_parsable_line = true;
        let context = match value.get("type").and_then(|value| value.as_str()) {
            Some("session.resume") => value.get("data").and_then(|data| data.get("context")),
            Some("session.context_changed") => value.get("data"),
            _ => None,
        };
        if let Some(context) = context {
            if let Some(cwd) = context["cwd"]
                .as_str()
                .or_else(|| context["gitRoot"].as_str())
                .filter(|cwd| !cwd.trim().is_empty())
            {
                metadata.cwd = Some(cwd.to_owned());
            }
            if let Some(repository) = context["repository"]
                .as_str()
                .filter(|repository| !repository.trim().is_empty())
            {
                metadata.repository = Some(repository.to_owned());
            }
        }
        if let Some(timestamp) = value
            .get("timestamp")
            .and_then(|value| value.as_str())
            .and_then(parse_timestamp)
        {
            started_at = Some(started_at.map_or(timestamp, |current| current.min(timestamp)));
            updated_at = Some(updated_at.map_or(timestamp, |current| current.max(timestamp)));
        }
        let content = value
            .get("data")
            .and_then(|data| data.get("content"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|content| !content.is_empty());
        match value.get("type").and_then(|value| value.as_str()) {
            Some("user.message")
                // parentAgentTaskId is native telemetry that can also occur
                // on main human messages. Match the parser's explicit author
                // markers instead of using a task association as authorship.
                if value["agentId"].as_str().is_none_or(str::is_empty)
                    && value["data"]["source"]
                    .as_str()
                    .is_none_or(str::is_empty)
                    && value["data"]["isAutopilotContinuation"].as_bool() != Some(true) =>
            {
                if let Some(content) = content {
                    user_message_count += 1;
                    if title.is_none() {
                        title = Some(short_title(content));
                    }
                }
            }
            Some("assistant.message")
                if content.is_some()
                    && value["agentId"].as_str().is_none_or(str::is_empty)
                    && value["data"]["parentToolCallId"].as_str().is_none() =>
            {
                agent_message_count += 1
            }
            _ => {}
        }
    }
    let project = metadata
        .repository
        .or_else(|| metadata.cwd.as_deref().and_then(project_label_from_cwd));
    let association = if metadata.cwd.is_some() {
        Association::Exact
    } else {
        Association::Unknown
    };
    let temporal_confidence = if started_at.is_some() {
        TemporalConfidence::Full
    } else if saw_parsable_line {
        TemporalConfidence::Partial
    } else {
        TemporalConfidence::None
    };
    Some(SessionInfo {
        session_id: session_id.to_owned(),
        agent: "copilot".to_owned(),
        project,
        repo_path: metadata.cwd,
        started_at,
        updated_at,
        message_count: user_message_count + agent_message_count,
        user_message_count,
        agent_message_count,
        title,
        source_path: path.to_path_buf(),
        association,
        temporal_confidence,
        session_kind: None,
    })
}

/// Discover oh-my-pi and upstream pi session files under one sessions root.
/// Nested tool-log directories are not sessions; the catalog admits only
/// direct `<encoded-cwd>/<timestamp>_<uuid>.jsonl` files.
pub fn discover_omp_sessions(
    sessions_root: &Path,
    modified_after: Option<SystemTime>,
    cwd_filter: Option<&str>,
) -> Vec<SessionInfo> {
    use crate::session_catalog::{AgentKind, SessionCatalog};
    match sessions_root.try_exists() {
        Ok(false) => return Vec::new(),
        Ok(true) => {}
        Err(error) => {
            eprintln!(
                "aicx: sessions: cannot inspect omp root {}: {error}",
                sessions_root.display()
            );
            return Vec::new();
        }
    }
    let sources = match SessionCatalog::new(AgentKind::Omp, sessions_root)
        .and_then(|catalog| catalog.scan_with_stats().result)
    {
        Ok(sources) => sources,
        Err(error) => {
            eprintln!("aicx: sessions: omp source discovery failed: {error}");
            return Vec::new();
        }
    };
    let cutoff = modified_after
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    let mut out = Vec::new();
    for source in sources {
        if cutoff.is_some_and(|cutoff| source.fingerprint.modified_unix_nanos < cutoff) {
            continue;
        }
        match scan_omp_session_file(&source.path, &source.source_id) {
            Some(info)
                if cwd_filter.is_none_or(|want| {
                    info.repo_path
                        .as_deref()
                        .is_some_and(|cwd| cwd_nests(want, cwd))
                }) =>
            {
                out.push(info)
            }
            Some(_) => {}
            None => eprintln!(
                "aicx: sessions: unreadable omp source {}",
                source.path.display()
            ),
        }
    }
    out
}

const OMP_DISPATCH_HEADS: &[&str] = &[
    "You are running under Vibecrafted core runtime.",
    "Read and follow the private task file: ",
];

/// Bounded session list metadata. Human rows follow the parser rule: a user
/// message is speech only when omp would treat it as typed by a person.
pub(crate) fn scan_omp_session_file(path: &Path, session_id: &str) -> Option<SessionInfo> {
    let file = crate::sanitize::open_file_validated(path).ok()?;
    let mut reader = BufReader::new(file);
    let parse_timestamp = |raw: &str| {
        DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|time| time.with_timezone(&Utc))
    };
    let mut cwd = None;
    let mut title = None;
    let mut started_at = None;
    let mut updated_at = None;
    let mut user_message_count = 0usize;
    let mut agent_message_count = 0usize;
    let mut saw_parsable_line = false;
    while let Some(line) =
        crate::sanitize::read_line_capped(&mut reader, crate::extraction::MAX_LINE_BYTES).ok()?
    {
        if line.exceeded {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.line.trim()) else {
            continue;
        };
        saw_parsable_line = true;
        if let Some(timestamp) = value
            .get("timestamp")
            .and_then(|value| value.as_str())
            .and_then(parse_timestamp)
        {
            started_at =
                Some(started_at.map_or(timestamp, |current: DateTime<Utc>| current.min(timestamp)));
            updated_at =
                Some(updated_at.map_or(timestamp, |current: DateTime<Utc>| current.max(timestamp)));
        }
        match value.get("type").and_then(|value| value.as_str()) {
            Some("title") => {
                if title.is_none()
                    && let Some(text) = value
                        .get("title")
                        .and_then(|value| value.as_str())
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                {
                    title = Some(short_title(text));
                }
            }
            Some("session") => {
                if let Some(path) = value
                    .get("cwd")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                {
                    cwd = Some(path.to_owned());
                }
                if let Some(timestamp) = value
                    .get("timestamp")
                    .and_then(|value| value.as_str())
                    .and_then(parse_timestamp)
                {
                    started_at = Some(
                        started_at
                            .map_or(timestamp, |current: DateTime<Utc>| current.min(timestamp)),
                    );
                }
            }
            Some("message") => {
                let Some(message) = value.get("message") else {
                    continue;
                };
                let content =
                    omp_message_text(message.get("content").unwrap_or(&serde_json::Value::Null));
                let trimmed = content.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match message.get("role").and_then(|value| value.as_str()) {
                    Some("user") if omp_user_is_human(message, trimmed) => {
                        user_message_count += 1;
                        if title.is_none() {
                            title = Some(short_title(trimmed));
                        }
                    }
                    Some("assistant") if omp_assistant_has_text(message) => {
                        agent_message_count += 1;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    let project = cwd.as_deref().and_then(project_label_from_cwd);
    let association = if cwd.is_some() {
        Association::Exact
    } else {
        Association::Unknown
    };
    let temporal_confidence = if started_at.is_some() {
        TemporalConfidence::Full
    } else if saw_parsable_line {
        TemporalConfidence::Partial
    } else {
        TemporalConfidence::None
    };
    Some(SessionInfo {
        session_id: session_id.to_owned(),
        agent: "omp".to_owned(),
        project,
        repo_path: cwd,
        started_at,
        updated_at,
        message_count: user_message_count + agent_message_count,
        user_message_count,
        agent_message_count,
        title,
        source_path: path.to_path_buf(),
        association,
        temporal_confidence,
        session_kind: None,
    })
}

/// Discover native Antigravity CLI and IDE conversation databases.
/// Each `<cascade-uuid>.db` under the conversations directory is one session.
/// Legacy `.pb` exports stay on the Gemini path.
pub fn discover_agy_sessions(
    sessions_root: &Path,
    modified_after: Option<SystemTime>,
    cwd_filter: Option<&str>,
) -> Vec<SessionInfo> {
    use crate::session_catalog::{AgentKind, SessionCatalog};
    match sessions_root.try_exists() {
        Ok(false) => return Vec::new(),
        Ok(true) => {}
        Err(error) => {
            eprintln!(
                "aicx: sessions: cannot inspect agy root {}: {error}",
                sessions_root.display()
            );
            return Vec::new();
        }
    }
    let sources = match SessionCatalog::new(AgentKind::Agy, sessions_root)
        .and_then(|catalog| catalog.scan_with_stats().result)
    {
        Ok(sources) => sources,
        Err(error) => {
            eprintln!("aicx: sessions: agy source discovery failed: {error}");
            return Vec::new();
        }
    };
    let cutoff = modified_after
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos());
    let mut out = Vec::new();
    for source in sources {
        if cutoff.is_some_and(|cutoff| source.fingerprint.modified_unix_nanos < cutoff) {
            continue;
        }
        match scan_agy_session_file(&source.path, &source.source_id) {
            Some(info)
                if cwd_filter.is_none_or(|want| {
                    info.repo_path
                        .as_deref()
                        .is_some_and(|cwd| cwd_nests(want, cwd))
                }) =>
            {
                out.push(info)
            }
            Some(_) => {}
            None => eprintln!(
                "aicx: sessions: unreadable agy source {}",
                source.path.display()
            ),
        }
    }
    out
}

pub(crate) fn scan_agy_session_file(path: &Path, session_id: &str) -> Option<SessionInfo> {
    #[cfg(feature = "app")]
    {
        scan_agy_session_file_app(path, session_id)
    }
    #[cfg(not(feature = "app"))]
    {
        Some(agy_session_stub(path, session_id))
    }
}

#[cfg(not(feature = "app"))]
fn agy_session_stub(path: &Path, session_id: &str) -> SessionInfo {
    SessionInfo {
        session_id: session_id.to_owned(),
        agent: "agy".to_owned(),
        project: None,
        repo_path: None,
        started_at: None,
        updated_at: None,
        message_count: 0,
        user_message_count: 0,
        agent_message_count: 0,
        title: None,
        source_path: path.to_path_buf(),
        association: Association::Unknown,
        temporal_confidence: TemporalConfidence::None,
        session_kind: None,
    }
}

#[cfg(feature = "app")]
fn scan_agy_session_file_app(path: &Path, session_id: &str) -> Option<SessionInfo> {
    let listing = crate::agy_store::read_listing(path).ok()?;
    let started_at = listing.started_at.as_deref().and_then(parse_rfc3339);
    let updated_at = listing.updated_at.as_deref().and_then(parse_rfc3339);
    // agy's own project name is a workspace label ("default-cli-project" or a
    // UUID), not a repository; the cwd names the repo like every other agent.
    // Without a cwd the session has no known project rather than a fake one.
    let project = listing
        .cwd
        .as_deref()
        .and_then(project_label_from_cwd)
        .or_else(|| {
            listing.project.clone().filter(|name| {
                !name.is_empty()
                    && name != "default-cli-project"
                    && !crate::uuid_shape::is_uuid(name)
            })
        });
    let association = if listing.cwd.is_some() {
        Association::Exact
    } else {
        Association::Unknown
    };
    let temporal_confidence = if started_at.is_some() || updated_at.is_some() {
        TemporalConfidence::Full
    } else {
        TemporalConfidence::None
    };
    Some(SessionInfo {
        session_id: session_id.to_owned(),
        agent: "agy".to_owned(),
        project,
        repo_path: listing.cwd,
        started_at,
        updated_at,
        message_count: listing.user_messages + listing.agent_messages,
        user_message_count: listing.user_messages,
        agent_message_count: listing.agent_messages,
        title: listing.title.as_deref().map(short_title),
        source_path: path.to_path_buf(),
        association,
        temporal_confidence,
        session_kind: None,
    })
}

#[cfg(feature = "app")]
fn parse_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn omp_message_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .and_then(|text| text.as_str())
                    .map(str::to_owned)
                    .or_else(|| item.as_str().map(str::to_owned))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn omp_user_is_human(message: &serde_json::Value, content: &str) -> bool {
    let attribution = message.get("attribution").and_then(|value| value.as_str());
    let synthetic = message
        .get("synthetic")
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let steering = message
        .get("steering")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
        || message
            .get("liveSteered")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
    let dispatch = OMP_DISPATCH_HEADS
        .iter()
        .any(|marker| content.trim_start().starts_with(marker));
    matches!(attribution, None | Some("user")) && !synthetic && !steering && !dispatch
}

fn omp_assistant_has_text(message: &serde_json::Value) -> bool {
    match message.get("content") {
        Some(serde_json::Value::String(text)) => !text.trim().is_empty(),
        Some(serde_json::Value::Array(items)) => items.iter().any(|item| {
            item.get("type").and_then(|value| value.as_str()) == Some("text")
                && item
                    .get("text")
                    .and_then(|value| value.as_str())
                    .is_some_and(|text| !text.trim().is_empty())
        }),
        _ => false,
    }
}

const KIMI_WIRE_FILENAME: &str = "wire.jsonl";

/// Discover Kimi Code CLI sessions under a sessions root
/// (`~/.kimi-code/sessions`). Each lane of a session is
/// `wd_<slug>_<hex>/session_<uuid>/agents/<agentId>/wire.jsonl`; the main
/// lane owns the bare session uuid, subagent lanes report the scoped
/// `<uuid>:<agentId>` — the same identities the session catalog and
/// `aicx extract kimi ...` use. Absolute time comes from the per-record
/// `time` epoch-millis stamps the wire carries. Tolerant: unreadable files
/// are counted and skipped, never abort the scan.
pub fn discover_kimi_sessions(
    sessions_root: &Path,
    modified_after: Option<SystemTime>,
) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let Ok(workspaces) = fs::read_dir(sessions_root) else {
        return out;
    };
    for workspace in workspaces.flatten() {
        let workspace_path = workspace.path();
        if !workspace_path.is_dir() {
            continue;
        }
        let project = workspace_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(kimi_project_from_workspace_dir);
        let Ok(sessions) = fs::read_dir(&workspace_path) else {
            continue;
        };
        for session in sessions.flatten() {
            let session_path = session.path();
            if !session_path.is_dir() {
                continue;
            }
            let Some(uuid) = session_path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("session_"))
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let Ok(lanes) = fs::read_dir(session_path.join("agents")) else {
                continue;
            };
            for lane in lanes.flatten() {
                let lane_path = lane.path();
                if !lane_path.is_dir() {
                    continue;
                }
                let agent_id = lane_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                if agent_id.is_empty() {
                    continue;
                }
                let wire = lane_path.join(KIMI_WIRE_FILENAME);
                if !wire.is_file() || older_than(&wire, modified_after) {
                    continue;
                }
                let session_id = if agent_id == "main" {
                    uuid.to_ascii_lowercase()
                } else {
                    format!("{}:{agent_id}", uuid.to_ascii_lowercase())
                };
                match scan_kimi_session_file(&wire, &session_id, project.as_deref()) {
                    Some(info) => out.push(info),
                    None => skipped += 1,
                }
            }
        }
    }
    if skipped > 0 {
        eprintln!("aicx: sessions: skipped {skipped} unreadable file(s) (kimi)");
    }
    out
}

/// `wd_<slug>_<hex>` → `<slug>`: the workspace slug is the project label
/// kimi itself chose; the trailing hex block is a content hash, not a name
/// segment. The slug is lossy (dashes inside path components are literal),
/// so it stays a label and never becomes a cwd claim.
fn kimi_project_from_workspace_dir(name: &str) -> Option<String> {
    let rest = name.strip_prefix("wd_")?;
    let slug = rest
        .rsplit_once('_')
        .filter(|(_, hex)| !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|(slug, _)| slug)
        .unwrap_or(rest);
    (!slug.is_empty()).then(|| slug.to_string())
}

/// Parse a single Kimi `wire.jsonl` into a [`SessionInfo`].
///
/// Conversation envelopes (same contract the `kimi` parser adapter
/// consumes): `context.append_message` carries the operator prompt
/// (`message.role = "user"`); `context.append_loop_event` carries the agent
/// surface, where `content.part` with `part.type = "text"` is the visible
/// assistant reply. Everything else is bookkeeping and counts toward
/// neither lane.
fn scan_kimi_session_file(
    path: &Path,
    session_id: &str,
    project: Option<&str>,
) -> Option<SessionInfo> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut started_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut user_message_count = 0usize;
    let mut agent_message_count = 0usize;
    let mut title: Option<String> = None;
    let mut saw_parsable_line = false;

    for line in reader.lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        saw_parsable_line = true;
        let stamp = value
            .get("time")
            .or_else(|| value.get("created_at"))
            .and_then(|t| t.as_u64())
            .and_then(|ms| DateTime::from_timestamp_millis(ms as i64));
        if let Some(stamp) = stamp {
            started_at.get_or_insert(stamp);
            updated_at = Some(stamp);
        }
        match value.get("type").and_then(|t| t.as_str()) {
            Some("context.append_message") => {
                let Some(message) = value.get("message") else {
                    continue;
                };
                if message.get("role").and_then(|r| r.as_str()) != Some("user") {
                    continue;
                }
                user_message_count += 1;
                if title.is_none() {
                    title = message
                        .get("content")
                        .and_then(|c| c.as_array())
                        .and_then(|parts| {
                            parts.iter().find_map(|p| {
                                p.get("text").and_then(|t| t.as_str()).map(short_title)
                            })
                        });
                }
            }
            Some("context.append_loop_event") => {
                let Some(event) = value.get("event") else {
                    continue;
                };
                if event.get("type").and_then(|t| t.as_str()) == Some("content.part")
                    && event
                        .get("part")
                        .and_then(|p| p.get("type"))
                        .and_then(|t| t.as_str())
                        == Some("text")
                {
                    agent_message_count += 1;
                }
            }
            _ => {}
        }
    }

    let temporal_confidence = if started_at.is_some() {
        TemporalConfidence::Full
    } else if saw_parsable_line {
        TemporalConfidence::Partial
    } else {
        TemporalConfidence::None
    };

    Some(SessionInfo {
        session_id: session_id.to_string(),
        agent: "kimi".to_string(),
        project: project.map(str::to_string),
        repo_path: None,
        started_at,
        updated_at,
        message_count: user_message_count + agent_message_count,
        user_message_count,
        agent_message_count,
        title,
        source_path: path.to_path_buf(),
        association: Association::Unknown,
        temporal_confidence,
        session_kind: None,
    })
}

/// Discover Cursor CLI agent sessions under a `projects` root
/// (`~/.cursor/projects`). Layout: `<slug>/agent-transcripts/<uuid>/<uuid>.jsonl`.
/// Rows carry no cwd or timestamps; the slug is the only on-disk cwd evidence
/// (lossy — dots and separators both became `-`), so the association is
/// [`Association::Inferred`], mirroring the Claude dir-name fallback. Absolute
/// time comes from the harness `<timestamp>` wrapper inside operator text when
/// present. Tolerant: unreadable files are counted and skipped, never abort
/// the scan.
pub fn discover_cursor_sessions(
    projects_root: &Path,
    modified_after: Option<SystemTime>,
    cwd_filter: Option<&str>,
) -> Vec<SessionInfo> {
    let mut out = Vec::new();
    let mut skipped = 0usize;
    let Ok(dirs) = fs::read_dir(projects_root) else {
        return out;
    };
    for dir_entry in dirs.flatten() {
        let dir_path = dir_entry.path();
        if !dir_path.is_dir() {
            continue;
        }
        let dir_name = dir_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let transcripts_dir = dir_path.join("agent-transcripts");
        if !transcripts_dir.is_dir() {
            continue;
        }

        // cwd prune in ENCODED space, mirroring the Claude pre-read prune:
        // the slug maps every non-alphanumeric run to one `-` (dots included),
        // so decoding before comparing would mis-prune hyphenated real paths.
        if let Some(want) = cwd_filter {
            let want_enc = encode_cursor_project_slug(want);
            let dir_lc = dir_name.to_lowercase();
            if !nests_under(&dir_lc, &want_enc, '-') && !nests_under(&want_enc, &dir_lc, '-') {
                continue;
            }
        }
        let decoded_cwd = decode_cursor_project_slug(&dir_name);

        let Ok(sessions) = fs::read_dir(&transcripts_dir) else {
            continue;
        };
        for session_entry in sessions.flatten() {
            let session_dir = session_entry.path();
            if !session_dir.is_dir() {
                continue;
            }
            let Some(uuid) = session_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let path = session_dir.join(format!("{uuid}.jsonl"));
            if !path.is_file() || older_than(&path, modified_after) {
                continue;
            }
            match scan_cursor_session_file(&path, decoded_cwd.as_deref()) {
                Some(info) => out.push(info),
                None => skipped += 1,
            }
        }
    }
    if skipped > 0 {
        eprintln!("aicx: sessions: skipped {skipped} unreadable file(s) (cursor)");
    }
    out
}

/// Encode a cwd the way Cursor names `~/.cursor/projects/<slug>`: every run of
/// non-alphanumeric characters collapses to one `-`, edges trimmed
/// (`/Users/user/.vibecrafted` → `users-user-vibecrafted`, lowercased). Used for ENCODED-space
/// cwd pruning; decoding stays lossy inference.
pub(crate) fn encode_cursor_project_slug(path: &str) -> String {
    let mut out = String::new();
    let mut last_was_dash = true;
    for ch in path.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            out.push('-');
            last_was_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// ENCODED-space repo-name containment for cursor-inferred paths: does the
/// encoded form of `path` carry the encoded `repo` name on `-` boundaries?
/// The slug is lossy (a hyphenated repo name decodes into path segments), so
/// decoded-space label/path comparisons can never re-find `mlx-batch-server`
/// — this is the only honest way to match a project filter against it.
#[cfg(any(feature = "app", test))]
pub(crate) fn encoded_slug_contains_repo(path: &str, repo: &str) -> bool {
    let hay = encode_cursor_project_slug(path);
    let want = encode_cursor_project_slug(repo);
    if want.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = hay[start..].find(&want) {
        let begin = start + pos;
        let end = begin + want.len();
        let left_ok = begin == 0 || hay.as_bytes()[begin - 1] == b'-';
        let right_ok = end == hay.len() || hay.as_bytes()[end] == b'-';
        if left_ok && right_ok {
            return true;
        }
        start = begin + 1;
    }
    false
}

/// Lossy slug → cwd inference (`users-user-vibecrafted` → `/Users/user/vibecrafted`).
/// Real hyphens and dots are indistinguishable from separators — callers mark
/// the result [`Association::Inferred`] and never compare it decoded.
fn decode_cursor_project_slug(slug: &str) -> Option<String> {
    if slug.is_empty() {
        return None;
    }
    Some(format!("/{}", slug.replace('-', "/")))
}

/// Parse a single Cursor transcript (`<uuid>.jsonl`) into a [`SessionInfo`].
/// Conversation rows are `{"role":"user"|"assistant","message":{"content":[…]}}`;
/// `{"type":"turn_ended"}` is a control row, not conversation.
fn scan_cursor_session_file(path: &Path, decoded_cwd: Option<&str>) -> Option<SessionInfo> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let session_id = path.file_stem().and_then(|s| s.to_str())?.to_string();

    let mut started_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut message_count = 0usize;
    let mut user_message_count = 0usize;
    let mut agent_message_count = 0usize;
    let mut title: Option<String> = None;
    // Set only after a line actually parses (TemporalConfidence idiom shared
    // with claude/codex/junie).
    let mut saw_parsable_line = false;

    for line in reader.lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        saw_parsable_line = true;

        let role = value.get("role").and_then(|v| v.as_str());
        let Some(blocks) = value
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_array())
        else {
            // A role row with a malformed/missing content array is still a
            // conversation row: count it so the session's message counts do
            // not silently understate the transcript (adapter-side coverage
            // reports the loss in detail).
            match role {
                Some("user") => {
                    message_count += 1;
                    user_message_count += 1;
                }
                Some("assistant") => {
                    message_count += 1;
                    agent_message_count += 1;
                }
                _ => {}
            }
            continue;
        };
        match role {
            Some("user") => {
                message_count += 1;
                user_message_count += 1;
                for block in blocks {
                    if block.get("type").and_then(|v| v.as_str()) != Some("text") {
                        continue;
                    }
                    let Some(text) = block.get("text").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if let Some(ts) = extract_cursor_wrapper_timestamp(text) {
                        started_at = Some(started_at.map_or(ts, |cur| cur.min(ts)));
                        updated_at = Some(updated_at.map_or(ts, |cur| cur.max(ts)));
                    }
                    if title.is_none() {
                        let speech = strip_cursor_wrappers(text);
                        if !speech.is_empty() {
                            title = Some(short_title(&speech));
                        }
                    }
                }
            }
            Some("assistant") => {
                message_count += 1;
                agent_message_count += 1;
            }
            _ => {}
        }
    }

    let (repo_path, association) = match decoded_cwd {
        Some(decoded) => (Some(decoded.to_string()), Association::Inferred),
        None => (None, Association::Unknown),
    };
    let project = repo_path.as_deref().and_then(project_label_from_cwd);
    let temporal_confidence = if started_at.is_some() {
        TemporalConfidence::Full
    } else if saw_parsable_line {
        TemporalConfidence::Partial
    } else {
        TemporalConfidence::None
    };

    Some(SessionInfo {
        session_id,
        agent: "cursor".to_string(),
        project,
        repo_path,
        started_at,
        updated_at,
        message_count,
        user_message_count,
        agent_message_count,
        title,
        source_path: path.to_path_buf(),
        association,
        temporal_confidence,
        session_kind: None,
    })
}

/// Harness wrappers observed in Cursor operator text. `<user_query>` wraps
/// speech (unwrapped, kept); the rest are harness metadata (dropped from the
/// title lane). Mirrors the parser adapter's taxonomy on purpose.
const CURSOR_WRAPPER_TAGS: &[&str] = &[
    "timestamp",
    "user_query",
    "system_notification",
    "system_reminder",
    "system-reminder",
    "manually_attached_skills",
];

/// Strip harness wrappers from operator text, keeping actual speech.
fn strip_cursor_wrappers(text: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some((start, tag, inner, end)) = find_cursor_wrapper(rest) {
        let before = rest[..start].trim();
        if !before.is_empty() {
            parts.push(before.to_owned());
        }
        if tag == "user_query" {
            let inner = inner.trim();
            if !inner.is_empty() {
                parts.push(inner.to_owned());
            }
        }
        rest = &rest[end..];
    }
    let tail = rest.trim();
    if !tail.is_empty() {
        parts.push(tail.to_owned());
    }
    parts.join("\n")
}

/// Locate the next recognized `<tag>…</tag>` span, returning the span start,
/// tag, inner body, and span end. Unrecognized tags stay text.
fn find_cursor_wrapper(text: &str) -> Option<(usize, &str, &str, usize)> {
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'<' {
            at += 1;
            continue;
        }
        let name_start = at + 1;
        let mut name_end = name_start;
        while name_end < bytes.len()
            && (bytes[name_end].is_ascii_alphanumeric()
                || bytes[name_end] == b'_'
                || bytes[name_end] == b'-')
        {
            name_end += 1;
        }
        if name_end == name_start || bytes.get(name_end) != Some(&b'>') {
            at += 1;
            continue;
        }
        let tag = &text[name_start..name_end];
        if !CURSOR_WRAPPER_TAGS.contains(&tag) {
            at = name_end + 1;
            continue;
        }
        let closing = format!("</{tag}>");
        let body_start = name_end + 1;
        // Unclosed recognized tag = content; skip it and keep scanning
        // (mirrors the adapter's find_next_wrapper).
        let Some(close_at) = text[body_start..].find(closing.as_str()) else {
            at = name_end + 1;
            continue;
        };
        let body_end = body_start + close_at;
        return Some((
            at,
            tag,
            &text[body_start..body_end],
            body_end + closing.len(),
        ));
    }
    None
}

/// Pull the harness `<timestamp>` wrapper out of operator text and parse it.
fn extract_cursor_wrapper_timestamp(text: &str) -> Option<DateTime<Utc>> {
    let start = text.find("<timestamp>")?;
    let rest = &text[start + "<timestamp>".len()..];
    let end = rest.find("</timestamp>")?;
    parse_cursor_harness_timestamp(rest[..end].trim())
}

/// Parse the Cursor harness timestamp idiom
/// (`Saturday, Aug 29, 2026, 8:50 AM (UTC+2)`) into absolute time.
/// Hand-parsed and fail-closed: anything off-shape is `None`, never a guess.
fn parse_cursor_harness_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    let without_weekday = match trimmed.split_once(',') {
        Some((head, tail))
            if matches!(
                head.trim(),
                "Monday" | "Tuesday" | "Wednesday" | "Thursday" | "Friday" | "Saturday" | "Sunday"
            ) =>
        {
            tail.trim()
        }
        _ => trimmed,
    };
    let (date_time, zone) = without_weekday.split_once('(')?;
    let offset_seconds = parse_cursor_utc_offset(zone.trim_end_matches(')').trim())?;

    let mut parts = date_time.trim().split(',');
    let month_day = parts.next()?.trim();
    let year: i32 = parts.next()?.trim().parse().ok()?;
    let time_ampm = parts.next()?.trim();
    if parts.next().is_some() {
        return None;
    }

    let (month_name, day_text) = month_day.split_once(' ')?;
    let month: u32 = match month_name {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let day: u32 = day_text.trim().parse().ok()?;

    let (clock, meridiem) = time_ampm.rsplit_once(' ')?;
    let (hour_text, minute_text) = clock.split_once(':')?;
    let mut hour: u32 = hour_text.parse().ok()?;
    let minute: u32 = minute_text.parse().ok()?;
    // 12-hour clock: only 1..=12 make sense next to AM/PM.
    if !(1..=12).contains(&hour) {
        return None;
    }
    match meridiem {
        "AM" => {
            if hour == 12 {
                hour = 0;
            }
        }
        "PM" => {
            if hour != 12 {
                hour += 12;
            }
        }
        _ => return None,
    }

    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
    let time = chrono::NaiveTime::from_hms_opt(hour, minute, 0)?;
    let naive = date.and_time(time);
    Some(DateTime::from_naive_utc_and_offset(
        naive - chrono::Duration::seconds(offset_seconds),
        Utc,
    ))
}

/// `UTC+2` / `UTC-5:30` / `UTC` → seconds east of Greenwich.
fn parse_cursor_utc_offset(zone: &str) -> Option<i64> {
    let rest = zone.strip_prefix("UTC")?;
    if rest.is_empty() {
        return Some(0);
    }
    let (sign, digits) = match rest.as_bytes().first()? {
        b'+' => (1i64, &rest[1..]),
        b'-' => (-1i64, &rest[1..]),
        _ => return None,
    };
    let (hours, minutes) = match digits.split_once(':') {
        Some((hours, minutes)) => (hours, minutes),
        None => (digits, "0"),
    };
    let hours: i64 = hours.parse().ok()?;
    let minutes: i64 = minutes.parse().ok()?;
    // Real UTC offsets top out at ±14:00 exactly — 14:59 is off-shape.
    if hours > 14 || minutes > 59 || (hours == 14 && minutes > 0) {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60))
}

/// Discover every first-class session source under `home`.
///
/// This is the shared discovery core for status surfaces that need to reason
/// about source-session freshness without duplicating provider walks. `cwd_filter`
/// is passed into providers that can cheaply prune by cwd before reading files;
/// [`select_sessions`] still applies the authoritative post-discovery filter.
pub fn discover_sessions_at(
    home: &Path,
    modified_after: Option<SystemTime>,
    cwd_filter: Option<&str>,
    agent: Option<&str>,
) -> Vec<SessionInfo> {
    let mut discovered = Vec::new();
    let agent = agent.map(|agent| {
        crate::session_catalog::AgentKind::parse(agent)
            .map(|kind| kind.as_str())
            .unwrap_or(agent)
    });
    if agent.is_none_or(|a| a == "claude") {
        discovered.extend(discover_claude_sessions(
            &crate::source_path::resolve_relative_root(home, ".claude/projects"),
            modified_after,
            cwd_filter,
        ));
    }
    if agent.is_none_or(|a| a == "codex") {
        discovered.extend(discover_codex_sessions(
            &crate::source_path::resolve_relative_root(home, ".codex/sessions"),
            modified_after,
        ));
    }
    if agent.is_none_or(|a| a == "grok") {
        discovered.extend(discover_grok_sessions(
            &crate::source_path::resolve_relative_root(home, ".grok/sessions"),
            modified_after,
            cwd_filter,
        ));
    }
    if agent.is_none_or(|a| a == "gemini") {
        discovered.extend(discover_gemini_sessions(
            &crate::source_path::resolve_relative_root(home, ".gemini/tmp"),
            modified_after,
            cwd_filter,
        ));
    }
    if agent.is_none_or(|a| a == "junie") {
        discovered.extend(discover_junie_sessions(
            &crate::source_path::resolve_relative_root(home, ".junie/sessions"),
            modified_after,
        ));
    }
    if agent.is_none_or(|a| a == "kimi") {
        discovered.extend(discover_kimi_sessions(
            &crate::source_path::resolve_relative_root(home, ".kimi-code/sessions"),
            modified_after,
        ));
    }
    if agent.is_none_or(|a| a == "cursor") {
        discovered.extend(discover_cursor_sessions(
            &crate::source_path::resolve_relative_root(home, ".cursor/projects"),
            modified_after,
            cwd_filter,
        ));
    }
    if agent.is_none_or(|a| a == "copilot") {
        for root in
            crate::source_path::provider_roots(crate::session_catalog::AgentKind::Copilot, home)
        {
            discovered.extend(discover_copilot_sessions(&root, modified_after, cwd_filter));
        }
    }
    if agent.is_none_or(|raw| {
        crate::session_catalog::AgentKind::parse(raw)
            == Some(crate::session_catalog::AgentKind::Omp)
    }) {
        for root in crate::source_path::provider_roots(crate::session_catalog::AgentKind::Omp, home)
        {
            discovered.extend(discover_omp_sessions(&root, modified_after, cwd_filter));
        }
    }
    if agent.is_none_or(|raw| {
        crate::session_catalog::AgentKind::parse(raw)
            == Some(crate::session_catalog::AgentKind::Agy)
    }) {
        for root in crate::source_path::provider_roots(crate::session_catalog::AgentKind::Agy, home)
        {
            discovered.extend(discover_agy_sessions(&root, modified_after, cwd_filter));
        }
    }
    discovered
}

/// Extract the trailing session-id segment from a codex rollout filename stem,
/// shaped `rollout-<YYYY-MM-DDThh-mm-ss>-<id>`. Returns `None` when the stem
/// does not follow that shape (callers then fall back to whole-stem matching).
fn codex_rollout_id_segment(stem: &str) -> Option<&str> {
    let rest = stem.strip_prefix("rollout-")?;
    // The timestamp block is a fixed 19-char `YYYY-MM-DDThh-mm-ss`.
    let ts = rest.get(..19)?;
    if rest.as_bytes().get(19) != Some(&b'-')
        || !ts
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == 'T')
    {
        return None;
    }
    rest.get(20..).filter(|id| !id.is_empty())
}

/// Locate a single session by id (or unique prefix) for `aicx session show`.
/// Fast for claude/codex/junie (the id is in the file/dir name, so no file is
/// read until a name matches); gemini falls back to a header scan (its id
/// lives inside the file). Returns the first match, trying
/// claude -> codex -> gemini -> junie. Within every branch an ambiguous
/// prefix resolves deterministically: candidates are sorted and a warning
/// names the match count before the first one wins.
pub fn find_session_by_id(home: &Path, id: &str) -> Option<SessionInfo> {
    // Claude: file stem IS the session id. Candidates are collected and
    // sorted so an ambiguous prefix resolves deterministically (warn + first
    // by path) instead of in fs::read_dir order — mirrors the codex/junie
    // branches.
    let claude_root = crate::source_path::resolve_relative_root(home, ".claude/projects");
    if let Ok(dirs) = fs::read_dir(&claude_root) {
        let mut candidates: Vec<(PathBuf, Option<String>)> = Vec::new();
        for d in dirs.flatten() {
            let dp = d.path();
            if !dp.is_dir() {
                continue;
            }
            let decoded = decode_claude_project_dir(
                dp.file_name().and_then(|n| n.to_str()).unwrap_or_default(),
            );
            let Ok(files) = fs::read_dir(&dp) else {
                continue;
            };
            for f in files.flatten() {
                let p = f.path();
                if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
                if stem.starts_with(id) {
                    candidates.push((p, decoded.clone()));
                }
            }
        }
        candidates.sort();
        if candidates.len() > 1 {
            eprintln!(
                "aicx: session: id '{id}' matches {} claude sessions; using the first (sorted)",
                candidates.len()
            );
        }
        for (p, decoded) in candidates {
            if let Some(info) = scan_claude_session_file(&p, decoded.as_deref()) {
                return Some(info);
            }
        }
    }

    // Codex: the filename embeds the uuid as the trailing segment of
    // `rollout-<timestamp>-<id>`; match a prefix of that segment (so an id
    // prefix never collides with the timestamp block), falling back to a
    // whole-stem prefix match for non-rollout-shaped names. Walk without
    // following symlinks and with the same depth cap as discovery.
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut stack = vec![(
        crate::source_path::resolve_relative_root(home, ".codex/sessions"),
        0usize,
    )];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for e in read.flatten() {
            let Ok(file_type) = e.file_type() else {
                continue;
            };
            let p = e.path();
            if file_type.is_dir() {
                if depth < MAX_CODEX_SCAN_DEPTH {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            if !file_type.is_file() || p.extension().and_then(|x| x.to_str()) != Some("jsonl") {
                continue;
            }
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            let matched = codex_rollout_id_segment(stem)
                .map_or_else(|| stem.starts_with(id), |seg| seg.starts_with(id));
            if matched {
                candidates.push(p);
            }
        }
    }
    // Deterministic on ambiguity: warn, then take the lexicographically first.
    candidates.sort();
    if candidates.len() > 1 {
        eprintln!(
            "aicx: session: id '{id}' matches {} codex rollouts; using the first (sorted)",
            candidates.len()
        );
    }
    for p in candidates {
        if let Some(info) = scan_codex_session_file(&p) {
            return Some(info);
        }
    }

    // Gemini: id lives in the header; scan (few files). Matches are collected
    // and sorted (session id, then path) so an ambiguous prefix resolves
    // deterministically with a warning — mirrors the codex/junie branches.
    let gemini_root = crate::source_path::resolve_relative_root(home, ".gemini/tmp");
    if let Ok(dirs) = fs::read_dir(&gemini_root) {
        let mut candidates: Vec<SessionInfo> = Vec::new();
        for d in dirs.flatten() {
            let dir_name = d
                .path()
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let Ok(files) = fs::read_dir(d.path().join("chats")) else {
                continue;
            };
            for f in files.flatten() {
                let p = f.path();
                let ext = p.extension().and_then(|x| x.to_str());
                if ext != Some("json") && ext != Some("jsonl") {
                    continue;
                }
                if let Some(info) = scan_gemini_session_file(&p, &dir_name)
                    && info.session_id.starts_with(id)
                {
                    candidates.push(info);
                }
            }
        }
        candidates.sort_by(|a, b| {
            a.session_id
                .cmp(&b.session_id)
                .then_with(|| a.source_path.cmp(&b.source_path))
        });
        if candidates.len() > 1 {
            eprintln!(
                "aicx: session: id '{id}' matches {} gemini sessions; using the first (sorted)",
                candidates.len()
            );
        }
        if let Some(info) = candidates.into_iter().next() {
            return Some(info);
        }
    }

    // Junie: the session id is the dir name minus the `session-` prefix; match
    // a prefix of that segment, no file read until a name matches. Sorted for
    // a deterministic pick on ambiguous prefixes (mirrors the codex branch).
    let junie_root = crate::source_path::resolve_relative_root(home, ".junie/sessions");
    if let Ok(dirs) = fs::read_dir(&junie_root) {
        let mut candidates: Vec<(String, PathBuf)> = Vec::new();
        for d in dirs.flatten() {
            let dp = d.path();
            if !dp.is_dir() {
                continue;
            }
            let Some(sid) = dp
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(JUNIE_SESSION_DIR_PREFIX))
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if !sid.starts_with(id) {
                continue;
            }
            let events = dp.join(JUNIE_EVENTS_FILENAME);
            if events.is_file() {
                candidates.push((sid.to_string(), events));
            }
        }
        candidates.sort();
        if candidates.len() > 1 {
            eprintln!(
                "aicx: session: id '{id}' matches {} junie sessions; using the first (sorted)",
                candidates.len()
            );
        }
        for (sid, events) in candidates {
            if let Some(info) = scan_junie_session_file(&events, &sid) {
                return Some(info);
            }
        }
    }

    // Grok: parent-dir UUID of chat_history.jsonl, or a rollout-shaped stem.
    // Discovery remaps the stem `chat_history` to that UUID.
    let grok_root = crate::source_path::resolve_relative_root(home, ".grok/sessions");
    if grok_root.is_dir() {
        let mut candidates: Vec<SessionInfo> = discover_grok_sessions(&grok_root, None, None)
            .into_iter()
            .filter(|info| info.session_id.starts_with(id))
            .collect();
        candidates.sort_by(|a, b| {
            a.session_id
                .cmp(&b.session_id)
                .then_with(|| a.source_path.cmp(&b.source_path))
        });
        if candidates.len() > 1 {
            eprintln!(
                "aicx: session: id '{id}' matches {} grok sessions; using the first (sorted)",
                candidates.len()
            );
        }
        if let Some(info) = candidates.into_iter().next() {
            return Some(info);
        }
    }

    // Kimi: the session uuid lives on the `session_<uuid>` dir three levels
    // above `wire.jsonl` (`wire.jsonl` → `<agentId>` → `agents` →
    // `session_<uuid>`); discovery maps each lane to its catalog identity
    // (bare uuid for `main`, `<uuid>:<agentId>` for subagents).
    let kimi_root = crate::source_path::resolve_relative_root(home, ".kimi-code/sessions");
    if kimi_root.is_dir() {
        let mut candidates: Vec<SessionInfo> = discover_kimi_sessions(&kimi_root, None)
            .into_iter()
            .filter(|info| info.session_id.starts_with(id))
            .collect();
        candidates.sort_by(|a, b| {
            a.session_id
                .cmp(&b.session_id)
                .then_with(|| a.source_path.cmp(&b.source_path))
        });
        if candidates.len() > 1 {
            eprintln!(
                "aicx: session: id '{id}' matches {} kimi sessions; using the first (sorted)",
                candidates.len()
            );
        }
        if let Some(info) = candidates.into_iter().next() {
            return Some(info);
        }
    }

    for copilot_root in
        crate::source_path::provider_roots(crate::session_catalog::AgentKind::Copilot, home)
    {
        if copilot_root.exists() {
            match crate::session_catalog::SessionCatalog::new(
                crate::session_catalog::AgentKind::Copilot,
                &copilot_root,
            )
            .and_then(|catalog| catalog.resolve(id))
            {
                Ok(resolved) => {
                    return scan_copilot_session_file(
                        &resolved.source.path,
                        &resolved.source.source_id,
                    );
                }
                Err(crate::session_catalog::CatalogError::Missing { .. }) => {}
                Err(error) => eprintln!("aicx: session: copilot lookup failed: {error}"),
            }
        }
    }

    for omp_root in crate::source_path::provider_roots(crate::session_catalog::AgentKind::Omp, home)
    {
        match omp_root.try_exists() {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                eprintln!(
                    "aicx: session: cannot inspect omp root {}: {error}",
                    omp_root.display()
                );
                continue;
            }
        }
        match crate::session_catalog::SessionCatalog::new(
            crate::session_catalog::AgentKind::Omp,
            &omp_root,
        )
        .and_then(|catalog| catalog.resolve(id))
        {
            Ok(resolved) => {
                return scan_omp_session_file(&resolved.source.path, &resolved.source.source_id);
            }
            Err(crate::session_catalog::CatalogError::Missing { .. }) => {}
            Err(error) => eprintln!("aicx: session: omp lookup failed: {error}"),
        }
    }

    for agy_root in crate::source_path::provider_roots(crate::session_catalog::AgentKind::Agy, home)
    {
        match agy_root.try_exists() {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                eprintln!(
                    "aicx: session: cannot inspect agy root {}: {error}",
                    agy_root.display()
                );
                continue;
            }
        }
        match crate::session_catalog::SessionCatalog::new(
            crate::session_catalog::AgentKind::Agy,
            &agy_root,
        )
        .and_then(|catalog| catalog.resolve(id))
        {
            Ok(resolved) => {
                return scan_agy_session_file(&resolved.source.path, &resolved.source.source_id);
            }
            Err(crate::session_catalog::CatalogError::Missing { .. }) => {}
            Err(error) => eprintln!("aicx: session: agy lookup failed: {error}"),
        }
    }
    None
}

fn short_title(text: &str) -> String {
    let first_line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let trimmed = first_line.trim();
    if trimmed.chars().count() <= 80 {
        trimmed.to_string()
    } else {
        let clipped: String = trimmed.chars().take(77).collect();
        format!("{clipped}...")
    }
}

/// Select sessions for `aicx sessions list`: optional agent filter, optional
/// cwd-association filter (keep sessions whose repo_path nests with `here`),
/// newest-first sort (by `updated_at`, falling back to `started_at`), then an
/// optional `limit` (0 = all). Pure so the list policy is testable without the
/// filesystem.
pub fn select_sessions(
    mut sessions: Vec<SessionInfo>,
    here: Option<&str>,
    agent: Option<&str>,
    since: Option<DateTime<Utc>>,
    limit: usize,
) -> Vec<SessionInfo> {
    if let Some(agent) = agent {
        // Canonicalize before comparing: discovery stores canonical names
        // ("cursor"), while callers may pass accepted aliases ("cursor-agent",
        // "gemini-antigravity"). Raw string equality made every alias filter
        // silently empty.
        let want = aicx_parser::engine::AgentKind::parse(agent)
            .map(|kind| kind.as_str())
            .unwrap_or(agent);
        sessions.retain(|s| s.agent == want);
    }
    if let Some(since) = since {
        // A session with NO timestamp survives the since-window: it is marked
        // "(no timestamp)" in the table (main.rs), never silently dated out —
        // aligns with COMMANDS.md "marked, never silently dated".
        sessions.retain(|s| s.updated_at.or(s.started_at).is_none_or(|t| t >= since));
    }
    if let Some(here) = here {
        sessions.retain(|s| {
            s.repo_path.as_deref().is_some_and(|p| {
                // Inferred repo paths were decoded from a lossy dir encoding
                // ('-' -> '/'), so compare those in the ENCODED space; exact
                // recorded cwds compare as real paths. Cursor's slug collapses
                // every non-alphanumeric run (dots, underscores too), so its
                // inferred paths need the cursor encoder on both sides — the
                // Claude '/'→'-' encoder would drop `/Users/user/.vibecrafted`.
                if s.association == Association::Inferred && s.agent == "cursor" {
                    cwd_nests_cursor_encoded(here, p)
                } else if s.association == Association::Inferred {
                    cwd_nests_encoded(here, p)
                } else {
                    cwd_nests(here, p)
                }
            })
        });
    }
    sessions.sort_by(|a, b| {
        let ta = a.updated_at.or(a.started_at);
        let tb = b.updated_at.or(b.started_at);
        // Tie-break on session_id so equal timestamps order deterministically
        // (a stable result under `limit`).
        tb.cmp(&ta).then_with(|| a.session_id.cmp(&b.session_id))
    });
    if limit > 0 {
        sessions.truncate(limit);
    }
    sessions
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn honest_count_claude_counts_human_rows_not_tool_results_or_meta() {
        let root = temp_root("honest_count_claude");
        let lines = [
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"Injected context"}}"#,
            r#"{"type":"user","message":{"role":"user","content":"First human turn"}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"pwd"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"Tool output is not speech"}]}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"Second human"},{"type":"text","text":"turn continues"},{"type":"tool_result","content":"More tool output"}]}}"#,
            r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"Compacted context"}}"#,
            r#"{"type":"user","message":{"role":"user","content":"<system-reminder>Injected reminder</system-reminder>"}}"#,
            r#"{"type":"user","message":{"role":"user","content":" "}}"#,
        ];
        write_session(&root, "session.jsonl", &lines);
        let info = scan_claude_session_file(&root.join("session.jsonl"), None).unwrap();
        assert_eq!(info.user_message_count, 2);
        assert_eq!(info.agent_message_count, 1);
        assert_eq!(
            info.message_count,
            lines.len(),
            "total still measures transport rows"
        );
        assert_eq!(info.title.as_deref(), Some("First human turn"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn honest_count_claude_tool_and_meta_only_session_has_no_human_turns() {
        let root = temp_root("honest_count_claude_empty");
        write_session(
            &root,
            "session.jsonl",
            &[
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"result"}]}}"#,
                r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"meta"}}"#,
            ],
        );
        let info = scan_claude_session_file(&root.join("session.jsonl"), None).unwrap();
        assert_eq!(info.user_message_count, 0);
        assert_eq!(info.title, None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copilot_task_telemetry_preserves_human_count_and_runtime_authorship_is_excluded() {
        let home = temp_root("copilot_authorship");
        let session = home.join("session-state").join("user-123-task-456");
        fs::create_dir_all(&session).unwrap();
        write_session(
            &session,
            "events.jsonl",
            &[
                r#"{"type":"user.message","data":{"content":"A human request","parentAgentTaskId":"native-task"}}"#,
                r#"{"type":"user.message","data":{"content":"Another human request"}}"#,
                r#"{"type":"user.message","agentId":"worker-agent","data":{"content":"Worker message","parentAgentTaskId":"native-task"}}"#,
                r#"{"type":"user.message","data":{"content":"Agent message","source":"agent-worker"}}"#,
                r#"{"type":"user.message","data":{"content":"Skill context","source":"skill-review"}}"#,
                r#"{"type":"user.message","data":{"content":"Harness continuation","isAutopilotContinuation":true}}"#,
                r#"{"type":"assistant.message","agentId":"worker-agent","data":{"content":"Worker response"}}"#,
                r#"{"type":"assistant.message","data":{"content":"Nested worker reply","parentToolCallId":"worker-call"}}"#,
                r#"{"type":"assistant.message","data":{"content":"Main response"}}"#,
            ],
        );
        let info =
            scan_copilot_session_file(&session.join("events.jsonl"), "user-123-task-456").unwrap();
        assert_eq!(info.user_message_count, 2);
        assert_eq!(info.agent_message_count, 1);
        assert_eq!(info.message_count, 3);
        assert_eq!(info.title.as_deref(), Some("A human request"));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn discovers_copilot_metadata_counts_and_exact_directory_identity() {
        crate::test_home::isolated_home!();
        let home = temp_root("copilot_metadata");
        let id = "12345678-1234-1234-1234-123456789abc";
        let root = home.join(".copilot").join("session-state");
        let session = root.join(id);
        fs::create_dir_all(&session).unwrap();
        write_session(
            &session,
            "events.jsonl",
            &[
                r#"{"type":"session.start","timestamp":"2026-06-01T12:00:00Z","data":{"sessionId":"logical-id","startTime":"2026-06-01T12:00:00Z","context":{"cwd":"/repos/owner/repo","repository":"owner/repo"}}}"#,
                r#"{"type":"user.message","timestamp":"2026-06-01T12:00:01Z","data":{"content":"Build the requested feature"}}"#,
                r#"{"type":"user.message","agentId":"worker-agent","timestamp":"2026-06-01T12:00:02Z","data":{"content":"internal worker prompt","parentAgentTaskId":"worker-task"}}"#,
                r#"{"type":"assistant.message","timestamp":"2026-06-01T12:00:03Z","data":{"content":"Implemented the feature"}}"#,
                r#"{"type":"assistant.message","timestamp":"2026-06-01T12:00:04Z","data":{"content":"","toolRequests":[{"name":"read_file"}]}}"#,
                r#"{"type":"session.shutdown","timestamp":"2026-06-01T12:00:05Z","data":{}}"#,
            ],
        );
        let info = discover_copilot_sessions(&root, None, None).pop().unwrap();
        assert_eq!(info.agent, "copilot");
        assert_eq!(info.session_id, id);
        assert_eq!(info.repo_path.as_deref(), Some("/repos/owner/repo"));
        assert_eq!(info.project.as_deref(), Some("owner/repo"));
        assert_eq!(info.user_message_count, 1);
        assert_eq!(info.agent_message_count, 1);
        assert_eq!(info.message_count, 2);
        assert_eq!(info.title.as_deref(), Some("Build the requested feature"));
        assert_eq!(
            info.updated_at.unwrap().to_rfc3339(),
            "2026-06-01T12:00:05+00:00"
        );
        assert_eq!(info.association, Association::Exact);
        assert_eq!(info.temporal_confidence, TemporalConfidence::Full);
        assert_eq!(
            find_session_by_id(&home, "12345678").unwrap().session_id,
            id
        );
        assert_eq!(
            discover_sessions_at(&home, None, None, Some("github-copilot-cli")).len(),
            1
        );
        assert!(discover_copilot_sessions(&root, None, Some("/repos/other")).is_empty());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn copilot_resume_beyond_header_updates_current_repo_and_malformed_sidecar_is_optional() {
        let home = temp_root("copilot_resume");
        let id = "12345678-1234-1234-1234-123456789abc";
        let root = home.join(".copilot").join("session-state");
        let session = root.join(id);
        fs::create_dir_all(&session).unwrap();
        let mut file = fs::File::create(session.join("events.jsonl")).unwrap();
        writeln!(file, r#"{{"type":"session.start","timestamp":"2026-06-01T12:00:00Z","data":{{"sessionId":"{id}","context":{{"cwd":"/repo/old","repository":"owner/old"}}}}}}"#).unwrap();
        for _ in 0..crate::session_catalog::MAX_HEADER_LINES {
            writeln!(file, r#"{{"type":"hook.end","data":{{}}}}"#).unwrap();
        }
        writeln!(file, r#"{{"type":"session.resume","timestamp":"2026-06-02T12:00:00Z","data":{{"context":{{"cwd":"/repo/new","repository":"owner/new"}}}}}}"#).unwrap();
        fs::write(session.join("workspace.yaml"), "cwd: [invalid\n").unwrap();
        let info = discover_copilot_sessions(&root, None, Some("/repo/new"))
            .pop()
            .unwrap();
        assert_eq!(info.session_id, id);
        assert_eq!(info.repo_path.as_deref(), Some("/repo/new"));
        assert_eq!(info.project.as_deref(), Some("owner/new"));
        assert_eq!(
            info.started_at.unwrap().to_rfc3339(),
            "2026-06-01T12:00:00+00:00"
        );
        assert_eq!(
            info.updated_at.unwrap().to_rfc3339(),
            "2026-06-02T12:00:00+00:00"
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn copilot_workspace_fallback_keeps_absolute_time_without_session_header() {
        let home = temp_root("copilot_sidecar");
        let id = "12345678-1234-1234-1234-123456789abc";
        let root = home.join(".copilot").join("session-state");
        let session = root.join(id);
        fs::create_dir_all(&session).unwrap();
        fs::write(
            session.join("events.jsonl"),
            "{\"type\":\"hook.end\",\"data\":{}}\n",
        )
        .unwrap();
        fs::write(session.join("workspace.yaml"), "id: wrong-sidecar-id\ncwd: /repo/fallback\nrepository: owner/fallback\nname: saved title\ncreated_at: '2026-06-01T12:00:00Z'\nupdated_at: '2026-06-02T12:00:00Z'\n").unwrap();
        let info = discover_copilot_sessions(&root, None, None).pop().unwrap();
        assert_eq!(info.session_id, id);
        assert_eq!(info.repo_path.as_deref(), Some("/repo/fallback"));
        assert_eq!(info.title.as_deref(), Some("saved title"));
        assert_eq!(info.temporal_confidence, TemporalConfidence::Full);
        assert_eq!(
            info.updated_at.unwrap().to_rfc3339(),
            "2026-06-02T12:00:00+00:00"
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn cursor_inferred_cwd_filter_survives_dots_and_underscores() {
        // Cursor slug: `/Users/user/.vibecrafted/my_repo` -> `users-user-vibecrafted-my-repo`,
        // decoded back (lossy) as `Users/user/vibecrafted/my/repo`. The Claude-style
        // encoder keeps the dot and underscore in `here`, so it can never match.
        let decoded = decode_cursor_project_slug("users-user-vibecrafted-my-repo")
            .expect("slug with a leading Users segment decodes");
        assert!(!cwd_nests_encoded(
            "/Users/user/.vibecrafted/my_repo",
            &decoded
        ));
        assert!(cwd_nests_cursor_encoded(
            "/Users/user/.vibecrafted/my_repo",
            &decoded
        ));
        // Nesting works both ways and a sibling never matches.
        assert!(cwd_nests_cursor_encoded(
            "/Users/user/.vibecrafted",
            &decoded
        ));
        assert!(!cwd_nests_cursor_encoded(
            "/Users/user/.vibecrafted/other",
            &decoded
        ));
    }

    fn write_session(dir: &Path, name: &str, lines: &[&str]) {
        let path = dir.join(name);
        let mut f = fs::File::create(&path).unwrap();
        for line in lines {
            writeln!(f, "{line}").unwrap();
        }
    }

    fn temp_root(tag: &str) -> PathBuf {
        let base =
            std::env::temp_dir().join(format!("aicx_sessions_test_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    /// Windows CI read `/fixtures/...` as relative and dropped the cwd; a Mac
    /// reading a synced Windows rollout dropped `C:\...` the same way.
    #[cfg(feature = "app")]
    #[test]
    fn codex_session_meta_keeps_a_cwd_absolute_on_any_platform() {
        let root = temp_root("codex_cwd_spelling");
        let id = "11111111-2222-3333-4444-555555555555";
        for (cwd, kept) in [
            ("/fixtures/vetcoders/codescribe", true),
            (r"C:\Users\user\codescribe", true),
            (r"\\server\share\codescribe", true),
            ("relative/codescribe", false),
            ("C:codescribe", false),
        ] {
            let path = root.join("rollout.jsonl");
            let line = serde_json::json!({
                "type": "session_meta",
                "timestamp": "2026-10-02T12:00:00Z",
                "payload": {"id": id, "cwd": cwd},
            });
            fs::write(&path, format!("{line}\n")).unwrap();
            let metadata = codex_session_metadata_from_source(&path).expect("metadata");
            assert_eq!(metadata.cwd.as_deref(), kept.then_some(cwd), "cwd {cwd:?}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(feature = "app")]
    #[test]
    fn a_codex_header_names_the_origin_of_its_prompts() {
        use crate::timeline::MessageOrigin as Origin;
        for (payload, origin) in [
            (serde_json::json!({"source": "cli"}), Origin::Person),
            (serde_json::json!({"source": "exec"}), Origin::Unattended),
            (
                serde_json::json!({"source": "cli", "thread_source": "automation"}),
                Origin::Program,
            ),
            (
                serde_json::json!({"source": {"subagent": "review"}}),
                Origin::Program,
            ),
            (serde_json::json!({"cwd": "/fixtures"}), Origin::Unstated),
        ] {
            assert_eq!(codex_message_origin(Some(&payload)), origin, "{payload}");
        }
    }

    #[test]
    fn discovers_claude_session_with_absolute_time_and_counts() {
        let root = temp_root("basic");
        let proj = root.join("-Users-user-Git-garden-builder");
        fs::create_dir_all(&proj).unwrap();
        write_session(
            &proj,
            "fa001223-1234.jsonl",
            &[
                r#"{"type":"user","cwd":"/Users/user/Git/garden-builder","sessionId":"fa001223","message":{"role":"user","content":"policz śliwy w sadzie"},"timestamp":"2026-06-08T01:42:13.000Z"}"#,
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"jasne"}]},"timestamp":"2026-06-08T01:42:23.000Z"}"#,
                r#"{"type":"user","message":{"role":"user","content":"dzięki"},"timestamp":"2026-06-08T01:45:00.000Z"}"#,
            ],
        );

        let sessions = discover_claude_sessions(&root, None, None);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.session_id, "fa001223-1234");
        assert_eq!(s.agent, "claude");
        // absolute time: full date + year, not bare HH:MM:SS
        assert_eq!(s.temporal_confidence, TemporalConfidence::Full);
        assert_eq!(
            s.started_at.unwrap().to_rfc3339(),
            "2026-06-08T01:42:13+00:00"
        );
        assert_eq!(
            s.updated_at.unwrap().to_rfc3339(),
            "2026-06-08T01:45:00+00:00"
        );
        // exact association from the recorded cwd
        assert_eq!(s.association, Association::Exact);
        assert_eq!(
            s.repo_path.as_deref(),
            Some("/Users/user/Git/garden-builder")
        );
        assert_eq!(s.project.as_deref(), Some("garden-builder"));
        // counts split user vs agent
        assert_eq!(s.message_count, 3);
        assert_eq!(s.user_message_count, 2);
        assert_eq!(s.agent_message_count, 1);
        assert_eq!(s.title.as_deref(), Some("policz śliwy w sadzie"));
    }

    #[test]
    fn serialized_session_exposes_rfc3339_timestamps() {
        let root = temp_root("serialize");
        let proj = root.join("-tmp-proj");
        fs::create_dir_all(&proj).unwrap();
        write_session(
            &proj,
            "s1.jsonl",
            &[
                r#"{"type":"user","message":{"role":"user","content":"x"},"timestamp":"2026-01-23T09:00:00.000Z"}"#,
            ],
        );
        let sessions = discover_claude_sessions(&root, None, None);
        let _ = fs::remove_dir_all(&root);
        let json = serde_json::to_string(&sessions[0]).unwrap();
        // year + full ISO date present in machine output (RFC3339, UTC as `Z`),
        // so recency is unambiguous — never a bare HH:MM:SS.
        assert!(json.contains("2026-01-23T09:00:00Z"), "json: {json}");
    }

    #[test]
    fn session_without_timestamps_is_marked_not_silently_full() {
        let root = temp_root("notime");
        let proj = root.join("-tmp-proj2");
        fs::create_dir_all(&proj).unwrap();
        write_session(
            &proj,
            "s2.jsonl",
            &[r#"{"type":"user","message":{"role":"user","content":"no time here"}}"#],
        );
        let sessions = discover_claude_sessions(&root, None, None);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(sessions[0].temporal_confidence, TemporalConfidence::Partial);
        assert!(sessions[0].started_at.is_none());
        // partial repo association inferred from the directory encoding
        assert_eq!(sessions[0].association, Association::Inferred);
    }

    #[test]
    fn cwd_prune_keeps_hyphenated_path_dirs() {
        // The project dir encodes cwd with '/'->'-'; a real hyphen (vc-workspace)
        // must NOT be mis-pruned by a lossy decode when matching --cwd.
        let root = temp_root("cwdprune");
        let proj = root.join("-Users-user-vc-workspace-aicx");
        fs::create_dir_all(&proj).unwrap();
        write_session(
            &proj,
            "h1.jsonl",
            &[
                r#"{"type":"user","cwd":"/Users/user/vc-workspace/aicx","message":{"role":"user","content":"x"},"timestamp":"2026-06-08T10:00:00.000Z"}"#,
            ],
        );

        // matching cwd (with the hyphen) keeps the session
        let kept = discover_claude_sessions(&root, None, Some("/Users/user/vc-workspace/aicx"));
        assert_eq!(kept.len(), 1, "hyphenated cwd must not be mis-pruned");

        // a different repo prunes the dir without reading
        let pruned = discover_claude_sessions(&root, None, Some("/Users/user/other-repo"));
        let _ = fs::remove_dir_all(&root);
        assert_eq!(pruned.len(), 0);
    }

    #[test]
    fn find_session_by_id_locates_claude_by_filename() {
        crate::test_home::isolated_home!();
        let home = temp_root("findsession");
        let proj = home.join(".claude").join("projects").join("-tmp-proj");
        fs::create_dir_all(&proj).unwrap();
        write_session(
            &proj,
            "abc12345-dead-beef.jsonl",
            &[
                r#"{"type":"user","cwd":"/tmp/proj","message":{"role":"user","content":"hi"},"timestamp":"2026-06-08T10:00:00.000Z"}"#,
            ],
        );

        // located by a prefix, no other agent roots present (tolerated)
        let found = find_session_by_id(&home, "abc12345");
        let _ = fs::remove_dir_all(&home);
        let s = found.expect("session found by id prefix");
        assert_eq!(s.session_id, "abc12345-dead-beef");
        assert_eq!(s.agent, "claude");

        // unknown id -> None
        let home2 = temp_root("findsession2");
        fs::create_dir_all(&home2).unwrap();
        let none = find_session_by_id(&home2, "nope");
        let _ = fs::remove_dir_all(&home2);
        assert!(none.is_none());
    }

    #[test]
    fn discovers_gemini_session_from_whole_file_json() {
        let root = temp_root("gemini");
        let chats = root.join("myproj").join("chats");
        fs::create_dir_all(&chats).unwrap();
        let doc = r#"{
          "sessionId":"116b0791-gemini",
          "projectHash":"abc",
          "startTime":"2026-03-22T20:43:32.318Z",
          "lastUpdated":"2026-03-22T20:43:53.023Z",
          "messages":[
            {"id":"1","type":"user","content":"zrób raport"},
            {"id":"2","type":"gemini","content":"ok"},
            {"id":"3","type":"gemini","content":"gotowe"}
          ]
        }"#;
        fs::write(chats.join("session-2026-03-22T20-43.json"), doc).unwrap();

        let sessions = discover_gemini_sessions(&root, None, None);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.agent, "gemini");
        assert_eq!(s.session_id, "116b0791-gemini");
        assert_eq!(s.project.as_deref(), Some("myproj"));
        // type=user vs type=gemini split
        assert_eq!(s.user_message_count, 1);
        assert_eq!(s.agent_message_count, 2);
        assert_eq!(s.message_count, 3);
        assert_eq!(s.title.as_deref(), Some("zrób raport"));
        assert_eq!(s.temporal_confidence, TemporalConfidence::Full);
        assert_eq!(
            s.started_at.unwrap().to_rfc3339(),
            "2026-03-22T20:43:32.318+00:00"
        );
        // gemini records only a project hash, never the cwd
        assert!(s.repo_path.is_none());
    }

    #[test]
    fn codex_subagent_provenance_becomes_session_kind() {
        let root = temp_root("codex_subagent");
        let day = root.join("2026").join("08").join("27");
        fs::create_dir_all(&day).unwrap();
        write_session(
            &day,
            "rollout-2026-08-27T03-35-14-fa0040db.jsonl",
            &[
                r#"{"timestamp":"2026-08-27T01:35:45.863Z","type":"session_meta","payload":{"id":"fa0040db-child","cwd":"/Users/user/Git/olive","source":{"subagent":{"other":"guardian"}}}}"#,
                r#"{"timestamp":"2026-08-27T01:35:46.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"The following is the Codex agent history whose request action you are assessing."}]}}"#,
            ],
        );
        let sessions = discover_codex_sessions(&root, None);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].session_kind.as_deref(),
            Some("subagent:guardian")
        );
    }

    /// Guardian exclusion is an EXACT contract, not a namespace sweep. A
    /// nickname that merely starts with the canonical value is an ordinary
    /// subagent doing real work: removing it from project intents would drop
    /// operator evidence on the floor.
    #[test]
    #[cfg(feature = "app")]
    fn only_the_canonical_guardian_kind_is_control_plane() {
        assert!(is_guardian_session_kind(Some("subagent:guardian")));
        assert!(!is_guardian_session_kind(Some("subagent:guardian-helper")));
        assert!(!is_guardian_session_kind(Some("subagent:guardianship")));
        assert!(!is_guardian_session_kind(Some("subagent:Hooke")));
        assert!(!is_guardian_session_kind(Some("subagent")));
        assert!(!is_guardian_session_kind(None));
    }

    /// The catalog column is a cache. A row cataloged before the column
    /// existed keeps `None` forever (the hot-window refresh never revisits an
    /// unchanged source), so the lane that opens the rollout has to be able to
    /// establish provenance itself.
    #[test]
    #[cfg(feature = "app")]
    fn provenance_resolves_from_the_source_when_the_catalog_row_is_cold() {
        let root = temp_root("cold_provenance");
        let day = root.join("2026").join("08").join("27");
        fs::create_dir_all(&day).unwrap();
        write_session(
            &day,
            "rollout-2026-08-27T03-35-45-fa0040db.jsonl",
            &[
                r#"{"timestamp":"2026-08-27T01:35:45.000Z","type":"session_meta","payload":{"id":"fa0040db-60f0","cwd":"/Users/user/Git/olive","source":{"subagent":{"other":"guardian"}}}}"#,
                r#"{"timestamp":"2026-08-27T01:35:46.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"Verdict: approve"}]}}"#,
            ],
        );
        let path = day.join("rollout-2026-08-27T03-35-45-fa0040db.jsonl");

        // Cold row: no cached value, resolved from the source itself.
        assert_eq!(
            resolve_session_kind("codex", None, &path).as_deref(),
            Some("subagent:guardian")
        );
        // A cached value is authoritative and costs no read.
        assert_eq!(
            resolve_session_kind("codex", Some("subagent:Hooke"), &path).as_deref(),
            Some("subagent:Hooke")
        );
        // Only Codex carries this provenance shape.
        assert_eq!(resolve_session_kind("claude", None, &path), None);
        let _ = fs::remove_dir_all(&root);
    }

    /// Finding: the probe is documented as bounded, but `BufRead::lines()`
    /// bounds only the record COUNT. A rollout that opens with an oversized or
    /// malformed record made the catalog allocate all of it per session.
    #[test]
    #[cfg(feature = "app")]
    fn an_oversized_leading_record_does_not_defeat_the_bounded_probe() {
        let root = temp_root("capped_probe");
        let day = root.join("2026").join("08").join("27");
        fs::create_dir_all(&day).unwrap();
        // An over-cap record that WOULD answer the probe if it were parsed,
        // followed by the real header. Reading it whole is not just expensive,
        // it is the wrong answer: a record too large to be a session header is
        // not the session header.
        let bloat = format!(
            r#"{{"timestamp":"2026-08-27T01:35:44.000Z","type":"session_meta","payload":{{"id":"padded","source":{{"subagent":{{"other":"from-the-oversized-record"}}}},"junk":"{}"}}}}"#,
            "x".repeat(crate::session_catalog::MAX_HEADER_LINE_BYTES * 2)
        );
        write_session(
            &day,
            "rollout-2026-08-27T03-35-44-fa0040dc.jsonl",
            &[
                &bloat,
                r#"{"timestamp":"2026-08-27T01:35:45.000Z","type":"session_meta","payload":{"id":"fa0040dc-60f0","cwd":"/Users/user/Git/olive","source":{"subagent":{"other":"guardian"}}}}"#,
            ],
        );
        let path = day.join("rollout-2026-08-27T03-35-44-fa0040dc.jsonl");

        // The over-cap record is skipped rather than reassembled, so the
        // answer comes from the header that follows it.
        assert_eq!(
            resolve_session_kind("codex", None, &path).as_deref(),
            Some("subagent:guardian")
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Finding: draining an over-cap record outside the byte cap made the
    /// per-session probe unbounded — any record size, times the record count —
    /// on the catalog hot path. The reader is capped like the catalog's own
    /// header read, so a record larger than the header ends the probe for both,
    /// and the full discovery scan a rebuild runs is what reads past it.
    #[test]
    #[cfg(feature = "app")]
    fn a_record_larger_than_the_header_ends_the_probe_as_it_ends_the_header() {
        let root = temp_root("probe_past_budget");
        let day = root.join("2026").join("08").join("27");
        fs::create_dir_all(&day).unwrap();
        let bloat = format!(
            r#"{{"timestamp":"2026-08-27T01:35:46.000Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"text":"{}"}}]}}}}"#,
            "x".repeat(crate::session_catalog::MAX_HEADER_BYTES + 4096)
        );
        let name = "rollout-2026-08-27T03-35-47-fa0040df.jsonl";
        write_session(
            &day,
            name,
            &[
                &bloat,
                r#"{"timestamp":"2026-08-27T01:35:47.000Z","type":"session_meta","payload":{"id":"fa0040df-60f0","cwd":"/Users/user/Git/olive","source":{"subagent":{"other":"guardian"}}}}"#,
            ],
        );
        let path = day.join(name);

        // Past the header for the probe, which reads no further than the cap —
        // the catalog's own header read stops there too
        // (`bounded_header_reader_never_crosses_byte_cap`).
        assert_eq!(resolve_session_kind("codex", None, &path), None);
        // The full scan a rebuild runs reads the whole rollout and finds it.
        assert_eq!(
            discover_codex_sessions(&root, None)[0]
                .session_kind
                .as_deref(),
            Some("subagent:guardian")
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Finding: the probe gave up after 64 records while the catalog reads a
    /// session's identity from up to `MAX_HEADER_LINES` header records. A
    /// guardian whose `session_meta` sat between the two limits was cataloged
    /// with its identity and without its provenance, and so reached project
    /// intents as an ordinary session.
    #[test]
    #[cfg(feature = "app")]
    fn the_probe_reads_as_far_as_the_catalog_reads_the_header() {
        let root = temp_root("probe_depth");
        let day = root.join("2026").join("08").join("27");
        fs::create_dir_all(&day).unwrap();
        let preamble: Vec<String> = (0..99)
            .map(|i| format!(r#"{{"type":"event_msg","payload":{{"type":"note","seq":{i}}}}}"#))
            .collect();
        let mut records: Vec<&str> = preamble.iter().map(String::as_str).collect();
        records.push(
            r#"{"timestamp":"2026-08-27T01:35:45.000Z","type":"session_meta","payload":{"id":"fa0040dd-60f0","cwd":"/Users/user/Git/olive","source":{"subagent":{"other":"guardian"}}}}"#,
        );
        assert!(records.len() > 64 && records.len() <= crate::session_catalog::MAX_HEADER_LINES);
        write_session(&day, "rollout-2026-08-27T03-35-45-fa0040dd.jsonl", &records);
        let path = day.join("rollout-2026-08-27T03-35-45-fa0040dd.jsonl");

        assert_eq!(
            resolve_session_kind("codex", None, &path).as_deref(),
            Some("subagent:guardian")
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Finding: the probe returned at the FIRST `session_meta`, kind or not,
    /// while the catalog scanner keeps reading later ones until one names a
    /// kind. A rollout whose provenance sits in a second header was cataloged
    /// ordinary on the cold path, and its guardian prompts reached intents.
    #[test]
    #[cfg(feature = "app")]
    fn the_probe_reads_past_a_session_meta_without_provenance() {
        let root = temp_root("probe_second_meta");
        let day = root.join("2026").join("08").join("27");
        fs::create_dir_all(&day).unwrap();
        let name = "rollout-2026-08-27T03-35-46-fa0040de.jsonl";
        write_session(
            &day,
            name,
            &[
                r#"{"timestamp":"2026-08-27T01:35:46.000Z","type":"session_meta","payload":{"id":"fa0040de-60f0","cwd":"/Users/user/Git/olive"}}"#,
                r#"{"timestamp":"2026-08-27T01:35:46.500Z","type":"session_meta","payload":{"id":"fa0040de-60f0","source":{"subagent":{"other":"guardian"}}}}"#,
            ],
        );
        let path = day.join(name);

        assert_eq!(
            resolve_session_kind("codex", None, &path).as_deref(),
            Some("subagent:guardian")
        );
        // The full scanner agrees, which is the contract the probe mirrors.
        assert_eq!(
            discover_codex_sessions(&root, None)[0]
                .session_kind
                .as_deref(),
            Some("subagent:guardian")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_plain_session_has_no_session_kind() {
        let root = temp_root("codex_plain_kind");
        let day = root.join("2026").join("08").join("27");
        fs::create_dir_all(&day).unwrap();
        write_session(
            &day,
            "rollout-2026-08-27T04-00-00-02b151ec.jsonl",
            &[
                r#"{"timestamp":"2026-08-27T02:00:00.000Z","type":"session_meta","payload":{"id":"02b151ec-plain","cwd":"/Users/user/Git/olive"}}"#,
                r#"{"timestamp":"2026-08-27T02:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"hej"}]}}"#,
            ],
        );
        let sessions = discover_codex_sessions(&root, None);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_kind, None);
    }

    #[test]
    fn discovers_codex_session_from_meta_and_message_stream() {
        let root = temp_root("codex");
        let day = root.join("2026").join("01").join("29");
        fs::create_dir_all(&day).unwrap();
        write_session(
            &day,
            "rollout-2026-01-29T13-58-09-fa001224.jsonl",
            &[
                r#"{"timestamp":"2026-01-29T12:58:09.421Z","type":"session_meta","payload":{"id":"fa001224-codex","cwd":"/Users/user/hosted/Vetcoders"}}"#,
                r#"{"timestamp":"2026-01-29T12:58:10.000Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"text":"bootstrap"}]}}"#,
                r#"{"timestamp":"2026-01-29T12:59:00.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"text":"dodaj rząd"}]}}"#,
                r#"{"timestamp":"2026-01-29T13:00:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"text":"liczę"}]}}"#,
            ],
        );
        let sessions = discover_codex_sessions(&root, None);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.agent, "codex");
        // canonical id from session_meta.payload.id, not the filename
        assert_eq!(s.session_id, "fa001224-codex");
        assert_eq!(s.project.as_deref(), Some("Vetcoders"));
        assert_eq!(s.association, Association::Exact);
        // developer row is NOT conversation — only user + assistant counted
        assert_eq!(s.user_message_count, 1);
        assert_eq!(s.agent_message_count, 1);
        assert_eq!(s.message_count, 2);
        assert_eq!(s.title.as_deref(), Some("dodaj rząd"));
        assert_eq!(s.temporal_confidence, TemporalConfidence::Full);
        assert_eq!(
            s.started_at.unwrap().to_rfc3339(),
            "2026-01-29T12:58:09.421+00:00"
        );
    }

    fn mk_info(id: &str, repo: Option<&str>, updated: &str) -> SessionInfo {
        SessionInfo {
            session_id: id.to_string(),
            agent: "claude".to_string(),
            project: repo.and_then(project_label_from_cwd),
            repo_path: repo.map(str::to_string),
            started_at: None,
            updated_at: Some(
                DateTime::parse_from_rfc3339(updated)
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            message_count: 1,
            user_message_count: 1,
            agent_message_count: 0,
            title: None,
            source_path: PathBuf::from(format!("/x/{id}.jsonl")),
            association: Association::Exact,
            temporal_confidence: TemporalConfidence::Full,
            session_kind: None,
        }
    }

    #[test]
    fn select_sessions_filters_by_cwd_and_sorts_newest_first() {
        let here = "/Users/user/repo-a";
        let sessions = vec![
            mk_info("aaa", Some("/Users/user/repo-a"), "2026-06-01T10:00:00Z"),
            mk_info("bbb", Some("/Users/user/repo-a"), "2026-06-08T10:00:00Z"),
            mk_info("ccc", Some("/Users/user/repo-b"), "2026-06-09T10:00:00Z"),
        ];

        // cwd filter keeps only repo-a, newest first
        let got = select_sessions(sessions.clone(), Some(here), None, None, 0);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].session_id, "bbb", "newest first");
        assert_eq!(got[1].session_id, "aaa");

        // limit clips after sort
        let limited = select_sessions(sessions.clone(), Some(here), None, None, 1);
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].session_id, "bbb");

        // no cwd filter -> all three, ccc (2026-06-09) newest
        let all = select_sessions(sessions.clone(), None, None, None, 0);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].session_id, "ccc");

        // since filter drops anything updated before the bound
        let recent = select_sessions(
            sessions,
            None,
            None,
            Some(
                DateTime::parse_from_rfc3339("2026-06-08T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            0,
        );
        assert_eq!(recent.len(), 2, "only bbb (06-08) and ccc (06-09) survive");
        assert!(recent.iter().all(|s| s.session_id != "aaa"));
    }

    #[test]
    fn cwd_nests_requires_segment_boundary() {
        // sibling with a shared prefix must NOT nest (both directions)
        assert!(!cwd_nests("/a/repo", "/a/repo-backup"));
        assert!(!cwd_nests("/a/repo-backup", "/a/repo"));
        assert!(!cwd_nests("/a/repository", "/a/repo"));
        // genuine nesting still works (both directions)
        assert!(cwd_nests("/a/repo/sub", "/a/repo"));
        assert!(cwd_nests("/a/repo", "/a/repo/sub"));
        // equality, case-insensitivity, trailing slash
        assert!(cwd_nests("/a/Repo", "/a/repo"));
        assert!(cwd_nests("/a/repo/", "/a/repo"));
    }

    #[test]
    fn cwd_prune_requires_encoded_segment_boundary() {
        // A dir whose encoded name merely shares a string prefix with the
        // encoded --cwd must be pruned: `repo` is not `repository`.
        let root = temp_root("cwdprune_boundary");
        let sibling = root.join("-Users-user-repository");
        fs::create_dir_all(&sibling).unwrap();
        write_session(
            &sibling,
            "x1.jsonl",
            &[
                r#"{"type":"user","cwd":"/Users/user/repository","message":{"role":"user","content":"x"},"timestamp":"2026-06-08T10:00:00.000Z"}"#,
            ],
        );
        let nested = root.join("-Users-user-repo-sub");
        fs::create_dir_all(&nested).unwrap();
        write_session(
            &nested,
            "x2.jsonl",
            &[
                r#"{"type":"user","cwd":"/Users/user/repo/sub","message":{"role":"user","content":"y"},"timestamp":"2026-06-08T11:00:00.000Z"}"#,
            ],
        );

        let got = discover_claude_sessions(&root, None, Some("/Users/user/repo"));
        let _ = fs::remove_dir_all(&root);
        assert_eq!(got.len(), 1, "repository pruned, repo/sub kept");
        assert_eq!(got[0].session_id, "x2");
    }

    #[test]
    fn select_sessions_keeps_sessions_without_timestamp_in_since_window() {
        // "marked, never silently dated": a no-timestamp session survives
        // --since (main.rs renders it as "(no timestamp)").
        let mut no_time = mk_info("notime", Some("/Users/user/repo-a"), "2026-06-01T10:00:00Z");
        no_time.updated_at = None;
        no_time.started_at = None;
        no_time.temporal_confidence = TemporalConfidence::None;
        let sessions = vec![
            no_time,
            mk_info("old", Some("/Users/user/repo-a"), "2026-06-01T10:00:00Z"),
            mk_info("new", Some("/Users/user/repo-a"), "2026-06-08T10:00:00Z"),
        ];
        let got = select_sessions(
            sessions,
            None,
            None,
            Some(
                DateTime::parse_from_rfc3339("2026-06-07T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            0,
        );
        let ids: Vec<&str> = got.iter().map(|s| s.session_id.as_str()).collect();
        assert!(ids.contains(&"notime"), "no-timestamp session survives");
        assert!(ids.contains(&"new"));
        assert!(!ids.contains(&"old"), "dated-out session is dropped");
        // no-timestamp sorts after dated sessions (None < Some, newest first)
        assert_eq!(ids.last(), Some(&"notime"));
    }

    #[test]
    fn select_sessions_sort_is_deterministic_on_equal_timestamps() {
        let sessions = vec![
            mk_info("zzz", None, "2026-06-08T10:00:00Z"),
            mk_info("aaa", None, "2026-06-08T10:00:00Z"),
            mk_info("mmm", None, "2026-06-08T10:00:00Z"),
        ];
        let got = select_sessions(sessions, None, None, None, 0);
        let ids: Vec<&str> = got.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, vec!["aaa", "mmm", "zzz"], "session_id tie-break");
        // limit now clips a stable head
        let sessions = vec![
            mk_info("zzz", None, "2026-06-08T10:00:00Z"),
            mk_info("aaa", None, "2026-06-08T10:00:00Z"),
        ];
        let one = select_sessions(sessions, None, None, None, 1);
        assert_eq!(one[0].session_id, "aaa");
    }

    #[test]
    fn select_sessions_matches_inferred_repo_in_encoded_space() {
        // Inferred repo_path comes from the lossy dir decode: the real cwd
        // /Users/user/vc-workspace/aicx decodes to /Users/user/vc/workspace/aicx.
        // Encoded-space matching must still associate it with --cwd.
        let mut inferred = mk_info(
            "inf",
            Some("/Users/user/vc/workspace/aicx"),
            "2026-06-08T10:00:00Z",
        );
        inferred.association = Association::Inferred;
        let got = select_sessions(
            vec![inferred.clone()],
            Some("/Users/user/vc-workspace/aicx"),
            None,
            None,
            0,
        );
        assert_eq!(got.len(), 1, "inferred match happens in encoded space");
        // and a non-matching cwd still drops it
        let none = select_sessions(vec![inferred], Some("/Users/user/other"), None, None, 0);
        assert!(none.is_empty());
    }

    #[test]
    fn garbage_only_file_reports_temporal_confidence_none() {
        // claude: no parsable record + no timestamp -> None, not Partial
        let root = temp_root("garbage_claude");
        let proj = root.join("-tmp-garbage");
        fs::create_dir_all(&proj).unwrap();
        write_session(&proj, "g1.jsonl", &["this is not json", "neither is this"]);
        let sessions = discover_claude_sessions(&root, None, None);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].temporal_confidence, TemporalConfidence::None);

        // codex: same rule
        let root = temp_root("garbage_codex");
        let day = root.join("2026").join("01").join("29");
        fs::create_dir_all(&day).unwrap();
        write_session(&day, "rollout-garbage.jsonl", &["{{{ not json"]);
        let sessions = discover_codex_sessions(&root, None);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].temporal_confidence, TemporalConfidence::None);
    }

    #[test]
    fn gemini_session_without_any_time_signal_reports_none() {
        let root = temp_root("gemini_notime");
        let chats = root.join("proj").join("chats");
        fs::create_dir_all(&chats).unwrap();
        // no startTime, no lastUpdated, no per-message timestamps -> None
        let no_time =
            r#"{"sessionId":"g-1","messages":[{"id":"1","type":"user","content":"hej"}]}"#;
        fs::write(chats.join("session-a.json"), no_time).unwrap();
        // only a per-message timestamp -> Partial (some signal, not absolute header time)
        let msg_time = r#"{"sessionId":"g-2","messages":[{"id":"1","type":"user","content":"hej","timestamp":"2026-06-08T10:00:00.000Z"}]}"#;
        fs::write(chats.join("session-b.json"), msg_time).unwrap();

        let mut sessions = discover_gemini_sessions(&root, None, None);
        let _ = fs::remove_dir_all(&root);
        sessions.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].session_id, "g-1");
        assert_eq!(sessions[0].temporal_confidence, TemporalConfidence::None);
        assert_eq!(sessions[1].session_id, "g-2");
        assert_eq!(sessions[1].temporal_confidence, TemporalConfidence::Partial);
    }

    #[test]
    fn find_session_by_id_codex_matches_id_segment_not_timestamp() {
        crate::test_home::isolated_home!();
        let home = temp_root("codexfind");
        let day = home.join(".codex").join("sessions").join("2026").join("01");
        fs::create_dir_all(&day).unwrap();
        write_session(
            &day,
            "rollout-2026-01-29T13-58-09-019c1111-aaaa.jsonl",
            &[
                r#"{"timestamp":"2026-01-29T12:58:09.421Z","type":"session_meta","payload":{"id":"019c1111-aaaa","cwd":"/tmp/a"}}"#,
            ],
        );
        write_session(
            &day,
            "rollout-2026-01-29T14-00-00-019c2222-bbbb.jsonl",
            &[
                r#"{"timestamp":"2026-01-29T13:00:00.000Z","type":"session_meta","payload":{"id":"019c2222-bbbb","cwd":"/tmp/b"}}"#,
            ],
        );

        // exact id-segment prefix resolves the right rollout
        let found = find_session_by_id(&home, "019c2222");
        assert_eq!(
            found.expect("found by id segment").session_id,
            "019c2222-bbbb"
        );
        // a timestamp-shaped prefix must NOT match (old `contains` would have)
        assert!(find_session_by_id(&home, "2026").is_none());
        // ambiguous prefix resolves deterministically (sorted, first wins)
        let ambiguous = find_session_by_id(&home, "019c");
        assert_eq!(
            ambiguous
                .expect("ambiguous prefix still resolves")
                .session_id,
            "019c1111-aaaa"
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn discovers_junie_session_with_compact_timestamps_and_counts() {
        let root = temp_root("junie");
        let session_dir = root.join("session-260408-214715-abcd");
        fs::create_dir_all(&session_dir).unwrap();
        write_session(
            &session_dir,
            "events.jsonl",
            &[
                r#"{"kind":"SessionA2uxEvent","event":{"state":"IN_PROGRESS","agentEvent":{"kind":"CurrentDirectoryUpdatedEvent","currentDirectory":"/tmp/repo"}}}"#,
                r#"{"kind":"UserPromptEvent","requestId":"prompt-260408-214823-br8l","prompt":"vc-init","presentablePrompt":"vc-init"}"#,
                r#"{"kind":"SessionA2uxEvent","event":{"state":"IN_PROGRESS","agentEvent":{"kind":"ResultBlockUpdatedEvent","stepId":"step-1","result":"Initial plan"}}}"#,
                r#"{"kind":"SessionA2uxEvent","event":{"state":"IN_PROGRESS","agentEvent":{"kind":"ResultBlockUpdatedEvent","stepId":"step-1","result":"Initial plan"}}}"#,
                r#"{"kind":"UserResponseEvent","prompt":"jedziemy","isChoice":true}"#,
                r#"{"kind":"SessionA2uxEvent","event":{"state":"IN_PROGRESS","agentEvent":{"kind":"ResultBlockUpdatedEvent","stepId":"step-1","result":"Refined plan"}}}"#,
            ],
        );

        let sessions = discover_junie_sessions(&root, None);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.agent, "junie");
        // id = dir name minus the `session-` prefix (extractor contract)
        assert_eq!(s.session_id, "260408-214715-abcd");
        // absolute time from dir-name anchor + prompt request id
        assert_eq!(s.temporal_confidence, TemporalConfidence::Full);
        assert_eq!(
            s.started_at.unwrap().to_rfc3339(),
            "2026-04-08T21:47:15+00:00"
        );
        assert_eq!(
            s.updated_at.unwrap().to_rfc3339(),
            "2026-04-08T21:48:23+00:00"
        );
        // cwd from CurrentDirectoryUpdatedEvent
        assert_eq!(s.repo_path.as_deref(), Some("/tmp/repo"));
        assert_eq!(s.project.as_deref(), Some("repo"));
        assert_eq!(s.association, Association::Exact);
        // duplicate streaming Result snapshot deduped; changed text counted
        assert_eq!(s.user_message_count, 2);
        assert_eq!(s.agent_message_count, 2);
        assert_eq!(s.message_count, 4);
        assert_eq!(s.title.as_deref(), Some("vc-init"));
    }

    #[test]
    fn junie_meta_prompt_is_not_an_operator_message_or_title() {
        let root = temp_root("junie_meta");
        let session_dir = root.join("session-260605-183024-junie");
        fs::create_dir_all(&session_dir).unwrap();
        write_session(
            &session_dir,
            "events.jsonl",
            &[
                r#"{"kind":"UserPromptEvent","requestId":"prompt-260605-183101-meta1","prompt":"Implement the suggested plan","customAttachments":[{"kind":"PlanAttachment"}]}"#,
                r#"{"kind":"UserPromptEvent","requestId":"prompt-260605-183102-real1","prompt":"real operator question"}"#,
            ],
        );
        let sessions = discover_junie_sessions(&root, None);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.user_message_count, 1, "meta prompt not counted");
        assert_eq!(s.title.as_deref(), Some("real operator question"));
    }

    #[test]
    fn junie_garbage_only_file_reports_temporal_none_without_anchor() {
        let root = temp_root("junie_garbage");
        // No parseable compact timestamp in the dir suffix, garbage content.
        let session_dir = root.join("session-opaque");
        fs::create_dir_all(&session_dir).unwrap();
        write_session(&session_dir, "events.jsonl", &["{{{ not json"]);
        let sessions = discover_junie_sessions(&root, None);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].temporal_confidence, TemporalConfidence::None);
        assert!(sessions[0].started_at.is_none());
    }

    #[test]
    fn find_session_by_id_locates_junie_by_dir_name() {
        crate::test_home::isolated_home!();
        let home = temp_root("junie_find");
        let session_dir = home
            .join(".junie")
            .join("sessions")
            .join("session-260408-214715-abcd");
        fs::create_dir_all(&session_dir).unwrap();
        write_session(
            &session_dir,
            "events.jsonl",
            &[
                r#"{"kind":"UserPromptEvent","requestId":"prompt-260408-214823-br8l","prompt":"hej"}"#,
            ],
        );
        let found = find_session_by_id(&home, "260408-214715");
        let _ = fs::remove_dir_all(&home);
        let s = found.expect("junie session found by id prefix");
        assert_eq!(s.agent, "junie");
        assert_eq!(s.session_id, "260408-214715-abcd");
    }

    #[test]
    fn find_session_by_id_claude_ambiguous_prefix_resolves_deterministically() {
        let home = temp_root("claude_ambiguous");
        // Two sessions sharing the `abc1` prefix in DIFFERENT project dirs:
        // fs::read_dir order is unspecified, so without sorting the winner
        // would be arbitrary. Sorted by path, `-proj-a` wins.
        let proj_a = home.join(".claude").join("projects").join("-proj-a");
        let proj_b = home.join(".claude").join("projects").join("-proj-b");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_b).unwrap();
        write_session(
            &proj_a,
            "abc1zzzz-in-a.jsonl",
            &[
                r#"{"type":"user","cwd":"/proj/a","message":{"role":"user","content":"a"},"timestamp":"2026-06-08T10:00:00.000Z"}"#,
            ],
        );
        write_session(
            &proj_b,
            "abc1aaaa-in-b.jsonl",
            &[
                r#"{"type":"user","cwd":"/proj/b","message":{"role":"user","content":"b"},"timestamp":"2026-06-08T11:00:00.000Z"}"#,
            ],
        );

        let found = find_session_by_id(&home, "abc1");
        let _ = fs::remove_dir_all(&home);
        let s = found.expect("ambiguous prefix still resolves");
        // Lexicographically first PATH wins (-proj-a sorts before -proj-b),
        // independent of read_dir enumeration order.
        assert_eq!(s.session_id, "abc1zzzz-in-a");
        assert_eq!(s.repo_path.as_deref(), Some("/proj/a"));
    }

    #[test]
    fn find_session_by_id_gemini_ambiguous_prefix_resolves_deterministically() {
        crate::test_home::isolated_home!();
        let home = temp_root("gemini_ambiguous");
        let chats = home.join(".gemini").join("tmp").join("proj").join("chats");
        fs::create_dir_all(&chats).unwrap();
        // Same `g-abc1` prefix; sorted by session id, `g-abc1-aaa` must win
        // even though its file name sorts AFTER the other one.
        fs::write(
            chats.join("session-1.json"),
            r#"{"sessionId":"g-abc1-zzz","messages":[{"id":"1","type":"user","content":"z"}]}"#,
        )
        .unwrap();
        fs::write(
            chats.join("session-2.json"),
            r#"{"sessionId":"g-abc1-aaa","messages":[{"id":"1","type":"user","content":"a"}]}"#,
        )
        .unwrap();

        let found = find_session_by_id(&home, "g-abc1");
        let _ = fs::remove_dir_all(&home);
        let s = found.expect("ambiguous prefix still resolves");
        assert_eq!(s.session_id, "g-abc1-aaa", "smallest session id wins");
    }

    /// Make `path` unreadable (mode 000). Returns false when permissions are
    /// not enforced (e.g. running as root) — callers then skip the assertion.
    #[cfg(unix)]
    fn make_unreadable(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        fs::read_to_string(path).is_err()
    }

    #[cfg(unix)]
    #[test]
    fn claude_unreadable_file_is_skipped_not_fatal() {
        let root = temp_root("unreadable_claude");
        let proj = root.join("-tmp-proj");
        fs::create_dir_all(&proj).unwrap();
        write_session(
            &proj,
            "good.jsonl",
            &[
                r#"{"type":"user","message":{"role":"user","content":"ok"},"timestamp":"2026-06-08T10:00:00.000Z"}"#,
            ],
        );
        write_session(&proj, "locked.jsonl", &["{}"]);
        if !make_unreadable(&proj.join("locked.jsonl")) {
            let _ = fs::remove_dir_all(&root);
            return; // root: permissions not enforced, nothing to verify
        }
        let sessions = discover_claude_sessions(&root, None, None);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(sessions.len(), 1, "unreadable file skipped, scan survives");
        assert_eq!(sessions[0].session_id, "good");
    }

    #[cfg(unix)]
    #[test]
    fn codex_unreadable_file_is_skipped_not_fatal() {
        let root = temp_root("unreadable_codex");
        let day = root.join("2026").join("01").join("29");
        fs::create_dir_all(&day).unwrap();
        write_session(
            &day,
            "rollout-good.jsonl",
            &[
                r#"{"timestamp":"2026-01-29T12:58:09.421Z","type":"session_meta","payload":{"id":"good-codex","cwd":"/tmp/a"}}"#,
            ],
        );
        write_session(&day, "rollout-locked.jsonl", &["{}"]);
        if !make_unreadable(&day.join("rollout-locked.jsonl")) {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let sessions = discover_codex_sessions(&root, None);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(sessions.len(), 1, "unreadable file skipped, scan survives");
        assert_eq!(sessions[0].session_id, "good-codex");
    }

    #[cfg(unix)]
    #[test]
    fn gemini_unreadable_file_is_skipped_not_fatal() {
        let root = temp_root("unreadable_gemini");
        let chats = root.join("proj").join("chats");
        fs::create_dir_all(&chats).unwrap();
        fs::write(
            chats.join("session-good.json"),
            r#"{"sessionId":"g-good","messages":[{"id":"1","type":"user","content":"hej"}]}"#,
        )
        .unwrap();
        fs::write(chats.join("session-locked.json"), "{}").unwrap();
        if !make_unreadable(&chats.join("session-locked.json")) {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let sessions = discover_gemini_sessions(&root, None, None);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(sessions.len(), 1, "unreadable file skipped, scan survives");
        assert_eq!(sessions[0].session_id, "g-good");
    }

    #[cfg(unix)]
    #[test]
    fn junie_unreadable_events_file_is_skipped_not_fatal() {
        let root = temp_root("unreadable_junie");
        let good = root.join("session-260408-214715-good");
        fs::create_dir_all(&good).unwrap();
        write_session(
            &good,
            "events.jsonl",
            &[
                r#"{"kind":"UserPromptEvent","requestId":"prompt-260408-214823-br8l","prompt":"hej"}"#,
            ],
        );
        let locked = root.join("session-260408-220000-lock");
        fs::create_dir_all(&locked).unwrap();
        write_session(&locked, "events.jsonl", &["{}"]);
        if !make_unreadable(&locked.join("events.jsonl")) {
            let _ = fs::remove_dir_all(&root);
            return;
        }
        let sessions = discover_junie_sessions(&root, None);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(sessions.len(), 1, "unreadable file skipped, scan survives");
        assert_eq!(sessions[0].session_id, "260408-214715-good");
    }

    #[cfg(unix)]
    #[test]
    fn codex_walk_does_not_follow_symlinks() {
        crate::test_home::isolated_home!();
        use std::os::unix::fs::symlink;
        let home = temp_root("codex_symlink_home");
        let root = home.join(".codex").join("sessions");
        fs::create_dir_all(&root).unwrap();
        // A synthetic rollout OUTSIDE the scan root, reachable only via symlinks.
        let outside = temp_root("codex_symlink_outside");
        write_session(
            &outside,
            "rollout-2026-01-29T13-58-09-fa001224.jsonl",
            &[
                r#"{"timestamp":"2026-01-29T12:58:09.421Z","type":"session_meta","payload":{"id":"fa001224-ext","cwd":"/tmp/x"}}"#,
            ],
        );
        // Cyclic dir symlink: following it would loop until the depth cap.
        symlink(&root, root.join("loop")).unwrap();
        // Dir symlink escaping the root + direct file symlink to a .jsonl.
        symlink(&outside, root.join("ext")).unwrap();
        symlink(
            outside.join("rollout-2026-01-29T13-58-09-fa001224.jsonl"),
            root.join("rollout-2026-01-29T13-58-09-fa001224.jsonl"),
        )
        .unwrap();

        // Discovery terminates and collects NOTHING through a symlink.
        let sessions = discover_codex_sessions(&root, None);
        assert!(
            sessions.is_empty(),
            "no session may arrive through a symlink: {sessions:?}"
        );
        // The find-by-id walk obeys the same rule.
        assert!(find_session_by_id(&home, "fa001224").is_none());
        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn codex_walk_caps_depth() {
        crate::test_home::isolated_home!();
        let home = temp_root("codex_depth_home");
        let root = home.join(".codex").join("sessions");
        // A rollout at the deepest scanned level (MAX_CODEX_SCAN_DEPTH dirs
        // below the root) is still found...
        let mut in_cap = root.clone();
        for i in 0..MAX_CODEX_SCAN_DEPTH {
            in_cap = in_cap.join(format!("d{i}"));
        }
        fs::create_dir_all(&in_cap).unwrap();
        write_session(
            &in_cap,
            "rollout-2026-01-29T13-58-09-incap1111.jsonl",
            &[
                r#"{"timestamp":"2026-01-29T12:58:09.421Z","type":"session_meta","payload":{"id":"incap1111","cwd":"/tmp/a"}}"#,
            ],
        );
        // ...one level deeper is beyond the cap and must NOT be found.
        let mut beyond = root.clone();
        for i in 0..(MAX_CODEX_SCAN_DEPTH + 1) {
            beyond = beyond.join(format!("e{i}"));
        }
        fs::create_dir_all(&beyond).unwrap();
        write_session(
            &beyond,
            "rollout-2026-01-29T14-00-00-beyond2222.jsonl",
            &[
                r#"{"timestamp":"2026-01-29T13:00:00.000Z","type":"session_meta","payload":{"id":"beyond2222","cwd":"/tmp/b"}}"#,
            ],
        );

        let sessions = discover_codex_sessions(&root, None);
        assert_eq!(sessions.len(), 1, "only the in-cap rollout is discovered");
        assert_eq!(sessions[0].session_id, "incap1111");
        // The find-by-id walk applies the same cap.
        assert!(find_session_by_id(&home, "incap1111").is_some());
        assert!(find_session_by_id(&home, "beyond2222").is_none());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_rollout_id_segment_parses_rollout_shape() {
        assert_eq!(
            codex_rollout_id_segment("rollout-2026-01-29T13-58-09-fa001224-aaaa"),
            Some("fa001224-aaaa")
        );
        // non-rollout shapes fall back to None (whole-stem match applies)
        assert_eq!(codex_rollout_id_segment("rollout-garbage"), None);
        assert_eq!(codex_rollout_id_segment("some-other-file"), None);
        assert_eq!(
            codex_rollout_id_segment("rollout-2026-01-29T13-58-09-"),
            None
        );
    }

    #[test]
    fn grok_chat_history_uses_parent_uuid_as_session_id() {
        crate::test_home::isolated_home!();
        let home = temp_root("grok_uuid_home");
        let dir = home
            .join(".grok")
            .join("sessions")
            .join("-Volumes-demo-workspace-Loctree-aicx")
            .join("fabe3fd2-0000-7000-8000-9528ede056ac");
        fs::create_dir_all(&dir).unwrap();
        write_session(
            &dir,
            "chat_history.jsonl",
            &[
                r#"{"type":"user","content":[{"type":"text","text":"hello grok"}],"timestamp":"2026-08-16T12:00:00Z"}"#,
            ],
        );
        let sessions = discover_grok_sessions(&home.join(".grok").join("sessions"), None, None);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].agent, "grok");
        assert_eq!(
            sessions[0].session_id,
            "fabe3fd2-0000-7000-8000-9528ede056ac"
        );
        assert_eq!(sessions[0].user_message_count, 1);
        assert!(find_session_by_id(&home, "fabe3fd2-0000").is_some());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn grok_percent_encoded_cwd_matches_checkout_and_ignores_sidecar_jsonl() {
        let home = temp_root("grok_percent_cwd");
        let dir = home
            .join(".grok")
            .join("sessions")
            .join("%2FVolumes%2Fdemo-workspace%2FLoctree%2Faicx")
            .join("fac467d3-0000-7000-8000-939a13dd6d05");
        fs::create_dir_all(&dir).unwrap();
        write_session(
            &dir,
            "chat_history.jsonl",
            &[
                r#"{"type":"system","content":"You are Grok"}"#,
                r#"{"type":"user","content":[{"type":"text","text":"<user_query>\nfix the filter\n</user_query>"}]}"#,
                r#"{"type":"assistant","content":"working"}"#,
            ],
        );
        write_session(
            &dir,
            "events.jsonl",
            &[r#"{"type":"event","name":"noise"}"#],
        );
        write_session(&dir, "updates.jsonl", &[r#"{"type":"update"}"#]);

        let root = home.join(".grok").join("sessions");
        let sessions =
            discover_grok_sessions(&root, None, Some("/Volumes/demo-workspace/Loctree/aicx"));
        assert_eq!(sessions.len(), 1, "sidecar jsonl files are not sessions");
        assert_eq!(
            sessions[0].session_id,
            "fac467d3-0000-7000-8000-939a13dd6d05"
        );
        assert_eq!(
            sessions[0].repo_path.as_deref(),
            Some("/Volumes/demo-workspace/Loctree/aicx")
        );
        assert_eq!(sessions[0].project.as_deref(), Some("aicx"));
        assert_eq!(sessions[0].user_message_count, 1);
        assert_eq!(sessions[0].agent_message_count, 1);
        assert_eq!(sessions[0].association, Association::Inferred);

        let selected = select_sessions(
            sessions.clone(),
            Some("/Volumes/demo-workspace/Loctree/aicx"),
            None,
            None,
            0,
        );
        assert_eq!(selected.len(), 1);

        let other = discover_grok_sessions(
            &root,
            None,
            Some("/Volumes/demo-workspace/vetcoders/vibecrafted"),
        );
        assert!(other.is_empty());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn project_label_resolves_worktrees_and_subdirs_to_the_main_repo() {
        let root = temp_root("wtlabel");
        let main = root.join("myrepo");
        fs::create_dir_all(main.join(".git").join("worktrees").join("inventory")).unwrap();
        let wt = root.join("wt").join("inventory-count");
        fs::create_dir_all(&wt).unwrap();
        fs::write(
            wt.join(".git"),
            format!(
                "gitdir: {}\n",
                main.join(".git/worktrees/inventory").display()
            ),
        )
        .unwrap();
        let sub = main.join("src").join("nested");
        fs::create_dir_all(&sub).unwrap();

        // Linked worktree cwd labels as the MAIN repo, not the worktree dir.
        assert_eq!(
            project_label_from_cwd(&wt.to_string_lossy()),
            Some("myrepo".to_string())
        );
        // A cwd deep inside the repo labels as the repo, not the subdir.
        assert_eq!(
            project_label_from_cwd(&sub.to_string_lossy()),
            Some("myrepo".to_string())
        );
        // Nonexistent paths keep the last-segment fallback.
        assert_eq!(
            project_label_from_cwd("/no/such/dir/lastseg"),
            Some("lastseg".to_string())
        );
        // Nonexistent fleet-worktree paths (sessions synced from another
        // machine) label as the repo, skipping the date-stamp segment.
        assert_eq!(
            project_label_from_cwd("/Users/user/example/depot/2020_0101/worktrees/inventory-count"),
            Some("depot".to_string())
        );
        assert_eq!(
            project_label_from_cwd("/no/such/repo/worktrees/task-dir"),
            Some("repo".to_string())
        );
        // An EXISTING non-git directory keeps its own last segment even when
        // the path contains a `worktrees` component — the layout heuristic is
        // reserved for paths that do not exist on this host.
        let plain = root.join("stash").join("worktrees").join("plain-dir");
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            project_label_from_cwd(&plain.to_string_lossy()),
            Some("plain-dir".to_string())
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn encoded_slug_matching_refinds_hyphenated_repo_names() {
        // The decoded path lost the hyphens ("/Users/user/libraxis/mlx/batch/server");
        // only ENCODED-space containment can re-find the repo name.
        let decoded = "/Users/user/libraxis/mlx/batch/server";
        assert!(encoded_slug_contains_repo(decoded, "mlx-batch-server"));
        assert!(encoded_slug_contains_repo(decoded, "libraxis"));
        assert!(!encoded_slug_contains_repo(decoded, "batch-server-extra"));
        assert!(!encoded_slug_contains_repo(decoded, "atch-server"));
        assert!(!encoded_slug_contains_repo(decoded, ""));
        // Deep worktree path: repo name sits mid-slug, still on boundaries.
        assert!(encoded_slug_contains_repo(
            "/volumes/demo-workspace/mtplx/engine/2026/worktrees/runner",
            "mtplx-engine"
        ));
    }

    #[test]
    fn select_sessions_accepts_agent_aliases() {
        // Regression for the alias hole: clap accepted `cursor-agent` but the
        // raw string filter matched nothing, so every alias listing was empty.
        let mk = |agent: &str| SessionInfo {
            session_id: format!("{agent}-s1"),
            agent: agent.to_string(),
            project: None,
            repo_path: None,
            started_at: None,
            updated_at: None,
            message_count: 1,
            user_message_count: 1,
            agent_message_count: 0,
            title: None,
            source_path: PathBuf::from("/dev/null"),
            association: Association::Inferred,
            temporal_confidence: TemporalConfidence::None,
            session_kind: None,
        };
        let sessions = vec![mk("cursor"), mk("claude"), mk("gemini")];
        let cursor = select_sessions(sessions.clone(), None, Some("cursor-agent"), None, 0);
        assert_eq!(cursor.len(), 1, "cursor-agent alias must match cursor rows");
        assert_eq!(cursor[0].agent, "cursor");
        let gemini = select_sessions(sessions.clone(), None, Some("gemini-antigravity"), None, 0);
        assert_eq!(
            gemini.len(),
            1,
            "gemini-antigravity alias must match gemini rows"
        );
        let unknown = select_sessions(sessions, None, Some("not-an-agent"), None, 0);
        assert!(unknown.is_empty(), "unknown agent still matches nothing");
    }

    #[test]
    fn discovers_cursor_session_with_wrapper_timestamp_and_prunes() {
        let root = temp_root("cursor");
        let session_dir = root
            .join("users-user-example-project")
            .join("agent-transcripts")
            .join("11111111-1111-4111-8111-111111111111");
        fs::create_dir_all(&session_dir).unwrap();
        write_session(
            &session_dir,
            "11111111-1111-4111-8111-111111111111.jsonl",
            &[
                r#"{"role":"user","message":{"content":[{"type":"text","text":"<timestamp>Saturday, Aug 29, 2026, 8:50 AM (UTC+2)</timestamp>\n<user_query>\nhello cursor\n</user_query>"}]}}"#,
                r#"{"role":"assistant","message":{"content":[{"type":"text","text":"hello operator"}]}}"#,
                r#"{"type":"turn_ended","status":"success"}"#,
            ],
        );

        let sessions = discover_cursor_sessions(&root, None, None);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.session_id, "11111111-1111-4111-8111-111111111111");
        assert_eq!(s.agent, "cursor");
        assert_eq!(s.user_message_count, 1);
        assert_eq!(s.agent_message_count, 1);
        assert_eq!(s.association, Association::Inferred);
        // Wrapper timestamp is the only wall-clock evidence on this transport.
        assert_eq!(
            s.started_at.unwrap().to_rfc3339(),
            "2026-08-29T06:50:00+00:00"
        );

        // cwd prune happens in ENCODED slug space: a matching cwd keeps the
        // session, a foreign cwd prunes the whole project dir.
        let kept = discover_cursor_sessions(&root, None, Some("/users/user/example/project"));
        assert_eq!(kept.len(), 1);
        let pruned = discover_cursor_sessions(&root, None, Some("/somewhere/else/entirely"));
        assert!(pruned.is_empty());

        // modified_after cutoff: a future cutoff excludes the file.
        let future = SystemTime::now() + std::time::Duration::from_secs(3600);
        let cut = discover_cursor_sessions(&root, Some(future), None);
        assert!(cut.is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
