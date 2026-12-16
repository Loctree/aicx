//! Derived full-history feed cache. This is deliberately not the lexical
//! extract cache: overlay must retain the census reader's complete conversation
//! and run the existing global classifier/caps independently for both lanes.

use super::{OverlayBuildStats, OverlayFeedItem, atomic_write_json, deduplicated_catalog_feed};
use crate::catalog::CatalogEntry;
use crate::extraction::conversation::ScopeReport;
use crate::source_index::ConversationCoverage;
use crate::source_path::SourceAllowlist;
use crate::timeline::TimelineEntry;
use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Bump for feed classification, census shaping, or frame serialization changes.
const CACHE_SCHEMA: &str = "aicx.overlay.catalog-feed.v4";
const CACHE_OWNER_SCHEMA: &str = "aicx.overlay.catalog-cache-owner.v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SourceFingerprint {
    len: u64,
    modified_ns: u128,
    created_ns: Option<u128>,
    // Inode + ctime detect atomic replacement and same-size, restored-mtime
    // edits. Metadata-only warm checks must not mistake these for unchanged.
    platform_identity: Vec<u64>,
    /// A native session can depend on an unchanged event stream and a changed
    /// workspace sidecar. Both overlay and ordinary readers share this key.
    bundle_fingerprint: Option<String>,
    /// Copilot `workspace.yaml` content digest, or `"absent"` when that
    /// sidecar is missing. `None` for sources that are not Copilot events.
    /// Omitted when `None` so ordinary-log cache keys stay valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace_sidecar: Option<String>,
    /// Antigravity `.db-wal` identity and length, including a recorded
    /// absence. `None` for sources that are not Antigravity databases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wal_sidecar: Option<WalSidecar>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum SourceState {
    Ready {
        path: PathBuf,
        // The fingerprint is the large variant. Keep it off the enum so a
        // missing or unavailable source does not carry those bytes.
        fingerprint: Box<SourceFingerprint>,
    },
    Missing,
    Unavailable {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SourceRow {
    entry: CatalogEntry,
    state: SourceState,
}

struct Snapshot {
    policy: String,
    key: String,
    rows: Vec<SourceRow>,
}

#[derive(Serialize, Deserialize)]
struct FeedCache {
    schema: String,
    key: String,
    checksum: String,
    items: Vec<OverlayFeedItem>,
    coverage_notes: Vec<String>,
    scope_receipts: Vec<(String, crate::source_index::ConversationScopeReceipt)>,
}

#[derive(Serialize, Deserialize)]
struct ConversationCache {
    schema: String,
    key: String,
    checksum: String,
    frames: Vec<TimelineEntry>,
    /// Scope of the WHOLE session, judged by the reader before the signal
    /// projection. The cached frames cannot rebuild it: workdirs seen only on
    /// tool calls and scopes `.aicxignore` hid are gone from them.
    scope: ScopeReport,
    coverage: ConversationCoverage,
    scope_receipt: crate::source_index::ConversationScopeReceipt,
    /// Policy, catalog row, and resolved path that produced these frames.
    /// The source fingerprint is not part of it, so a live append can reuse
    /// the slot. Slots written before this field existed deserialize as
    /// `None`: an exact key hit still accepts them, and a busy-writer
    /// fallback rejects them rather than guessing which policy they served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provenance: Option<String>,
    /// Length, file identity, and companion sidecars captured when these
    /// frames were read. Busy fallback may reuse the slot only when the
    /// event file is still that generation and at least this long, and the
    /// workspace and WAL evidence still match. Absent on older slots: an
    /// exact key hit still accepts them, and fallback rejects them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_generation: Option<SourceGeneration>,
}

/// Prefix evidence for one complete read.
///
/// The event file's identity is the part an append does not change: Unix
/// device and inode, or Windows creation time. Its length may grow. When the
/// length does not grow, mtime and the full platform identity (ctime included)
/// must match too: a same-length edit keeps the inode. Older slots omit that
/// metadata and deserialize as `None`, so a same-length live file is not
/// proven unchanged and fallback refuses it. A longer file is still an append.
///
/// Residual: a rewrite of an earlier prefix followed by a further append still
/// looks like growth. The prefix is not hashed. A same-length rewrite that
/// lands in the same timestamp tick as the previous write is also invisible
/// to mtime and ctime. WAL rewrites are outside that residual; their
/// frame-header digest is compared exactly.
///
/// Copilot `workspace.yaml` is not an event stream, so its digest must match
/// exactly, including a recorded absence. An Antigravity `.db-wal` frame can
/// supersede pages already read, so that sidecar's identity, length, header,
/// and frame-header digest must all match. A longer WAL is not a prefix.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SourceGeneration {
    len: u64,
    identity: Vec<u64>,
    /// `None` when the source is not a Copilot events file. Older slots omit
    /// this and deserialize as `None`, so fallback refuses them once the live
    /// source carries workspace evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<String>,
    /// `None` when the source is not an Antigravity database. Same fallback
    /// rule as `workspace` for slots written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wal: Option<WalSidecar>,
    /// mtime of the bytes that were read. Compared only when `len` did not grow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modified_ns: Option<u128>,
    /// Birth time, when the filesystem has one. Compared only at equal length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_ns: Option<u128>,
    /// Full platform identity, including ctime. Compared only at equal length:
    /// an append may move ctime, a same-length edit may not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    platform_identity: Option<Vec<u64>>,
}

/// Identity, length, and header of an Antigravity `.db-wal`. `present: false`
/// is a recorded absence, distinct from a source that has no WAL contract.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct WalSidecar {
    present: bool,
    len: u64,
    identity: Vec<u64>,
    /// First 32 bytes of the WAL header, hex-encoded: magic, version, page
    /// size, checkpoint sequence, and the two salt words. Older slots omit
    /// it and deserialize as `None`, so fallback refuses them once the live
    /// WAL has a header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    header: Option<String>,
    /// sha256 of every 24-byte frame header. A second commit after
    /// `wal_checkpoint(RESTART)` can rewrite a page inside the retained
    /// allocation without moving the inode, the length, or the 32-byte
    /// header. Older slots omit this and fallback refuses them once the live
    /// WAL has frame evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frames: Option<String>,
}

/// SQLite's WAL header is 32 bytes. The checkpoint sequence and salt live here
/// and change when `wal_checkpoint(RESTART)` resets the log. The next commit
/// can then rewrite a frame without touching those 32 bytes.
const WAL_HEADER_BYTES: u64 = 32;
/// Each WAL frame starts with a 24-byte header (page number, db size, salt,
/// checksum) followed by one page. The checksum covers the page, so a rewrite
/// inside the retained allocation moves this header and not the file header.
const WAL_FRAME_HEADER_BYTES: usize = 24;
/// A writer can append between the two identity samples. Retry that race a
/// few times, then accept the latest sample when every change was a longer
/// file of the same identity with the same sidecars.
const IDENTITY_CHECK_ATTEMPTS: usize = 4;

#[derive(Serialize, Deserialize)]
struct OutputReceipt {
    schema: String,
    revision: String,
    checksum: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct CacheOwner {
    schema: String,
    repo_id: String,
    canonical_home_digest: String,
}

pub(super) type ConversationRead = (
    PathBuf,
    Vec<TimelineEntry>,
    ScopeReport,
    ConversationCoverage,
);

/// Reuse the validated whole-conversation cache for source readers as well as
/// overlay. This does not publish or mutate the lexical CURRENT generation.
pub(super) fn load_source_conversation(
    home: &Path,
    entry: &CatalogEntry,
) -> Result<(ConversationRead, bool)> {
    load_source_conversation_inner(home, entry, true)?
        .context("source conversation parse returned no result")
}

/// Read an existing validated conversation without filling a cold cache.
pub(super) fn peek_source_conversation(
    home: &Path,
    entry: &CatalogEntry,
) -> Result<Option<ConversationRead>> {
    Ok(load_source_conversation_inner(home, entry, false)?.map(|(read, _)| read))
}

fn load_source_conversation_inner(
    home: &Path,
    entry: &CatalogEntry,
    allow_source_parse: bool,
) -> Result<Option<(ConversationRead, bool)>> {
    let allow = source_allowlist(home);
    let state = source_state(&allow, &entry.source_path);
    let SourceState::Ready { path, .. } = &state else {
        bail!("intent source is missing, unreadable, or outside the source allowlist");
    };
    let canonical_home = home
        .canonicalize()
        .context("canonicalize reader cache home")?;
    let root = canonical_home.join("reader-conversations-v1");
    match fs::symlink_metadata(&root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            bail!("reader conversation cache must be a regular directory");
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !allow_source_parse => {
            return Ok(None);
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).context("inspect reader conversation cache");
        }
        _ => {}
    }
    if allow_source_parse {
        fs::create_dir_all(&root)?;
    }
    if root.canonicalize()?.parent() != Some(canonical_home.as_path()) {
        bail!("reader conversation cache escapes its AICX home");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(&root)?.permissions().mode() & 0o777 != 0o700 {
            if !allow_source_parse {
                bail!("reader conversation cache is not private");
            }
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
    }
    let root_identity = fs::symlink_metadata(&root)?;
    validate_reader_root(&root, &canonical_home, &root_identity)?;
    if !allow_source_parse
        && !existing_cache_owner_matches(&root, &expected_cache_owner(home, "aicx/reader")?)?
    {
        if directory_has_source_slot_name(&root)? {
            bail!("reader source cache slots have no valid owner marker");
        }
        return Ok(None);
    }
    claim_cache_owner(&root, home, "aicx/reader")?;
    validate_reader_root(&root, &canonical_home, &root_identity)?;
    let row = SourceRow {
        entry: entry.clone(),
        state: state.clone(),
    };
    let policy = source_policy(home, "aicx/reader")?;
    let key = digest(&(&policy, &row))?;
    let slot = root.join(source_slot_name(&row)?);
    let unchanged = || -> Result<()> {
        validate_reader_root(&root, &canonical_home, &root_identity)?;
        if source_state(&allow, &entry.source_path) != state
            || source_policy(home, "aicx/reader")? != policy
        {
            bail!(
                "intent source or ignore policy changed during its read; retry after the writer settles"
            );
        }
        Ok(())
    };
    unchanged()?;
    if let Some(saved) = read_json::<ConversationCache>(&root, &slot)?
        && saved.schema == CACHE_SCHEMA
        && saved.key == key
        && saved.coverage.cacheable()
        && saved.checksum
            == digest(&(
                &saved.frames,
                &saved.scope,
                &saved.coverage,
                &saved.scope_receipt,
            ))?
        && crate::source_index::conversation_scope_receipt_is_current(entry, &saved.scope_receipt)
    {
        unchanged()?;
        if !crate::source_index::conversation_scope_receipt_is_current(entry, &saved.scope_receipt)
        {
            bail!("intent source repository layout changed during its cache read");
        }
        return Ok(Some((
            (path.clone(), saved.frames, saved.scope, saved.coverage),
            true,
        )));
    }
    if !allow_source_parse {
        unchanged()?;
        return Ok(None);
    }
    let (read_path, frames, scope, coverage, scope_receipt) =
        crate::source_index::read_catalog_conversation_checked_with_scope_receipt_at(home, entry)?;
    validate_reader_root(&root, &canonical_home, &root_identity)?;
    if source_policy(home, "aicx/reader")? != policy {
        bail!(
            "intent source or ignore policy changed during its read; retry after the writer settles"
        );
    }
    if read_path != *path {
        bail!("intent source changed resolved path during its read");
    }
    if !crate::source_index::conversation_scope_receipt_is_current(entry, &scope_receipt) {
        bail!("intent source repository layout changed during its read");
    }
    let after_state = source_state(&allow, &entry.source_path);
    if !matches!(&after_state, SourceState::Ready { path: after_path, .. } if after_path == path) {
        bail!(
            "intent source or ignore policy changed during its read; retry after the writer settles"
        );
    }
    if coverage.cacheable() && after_state == state {
        atomic_write_json(
            &slot,
            &ConversationCache {
                schema: CACHE_SCHEMA.to_owned(),
                key,
                checksum: digest(&(&frames, &scope, &coverage, &scope_receipt))?,
                frames: frames.clone(),
                scope: scope.clone(),
                coverage: coverage.clone(),
                scope_receipt: scope_receipt.clone(),
                provenance: None,
                source_generation: None,
            },
        )?;
        validate_reader_root(&root, &canonical_home, &root_identity)?;
        if source_policy(home, "aicx/reader")? != policy {
            let _ = fs::remove_file(&slot);
            bail!(
                "intent source or ignore policy changed during its read; retry after the writer settles"
            );
        }
        if source_state(&allow, &entry.source_path) != state {
            let _ = fs::remove_file(&slot);
        } else if !crate::source_index::conversation_scope_receipt_is_current(entry, &scope_receipt)
        {
            let _ = fs::remove_file(&slot);
            bail!("intent source repository layout changed while publishing its cache");
        }
    }
    Ok(Some(((read_path, frames, scope, coverage), false)))
}

fn validate_reader_root(root: &Path, home: &Path, pinned: &fs::Metadata) -> Result<()> {
    let current = fs::symlink_metadata(root)?;
    if current.file_type().is_symlink()
        || !current.is_dir()
        || root.canonicalize()?.parent() != Some(home)
    {
        bail!("reader cache directory changed its home boundary");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if current.dev() != pinned.dev() || current.ino() != pinned.ino() {
            bail!("reader cache directory identity changed during its read");
        }
    }
    #[cfg(not(unix))]
    if current.created().ok() != pinned.created().ok() {
        bail!("reader cache directory identity changed during its read");
    }
    Ok(())
}

pub(super) fn output_has_receipt(root: &Path, output: &super::OverlayDocument) -> Result<bool> {
    Ok(
        read_json::<OutputReceipt>(root, &root.join("materialized-output-v1.json"))?.is_some_and(
            |receipt| {
                receipt.schema == CACHE_SCHEMA
                    && receipt.revision == output.overlay_revision
                    && digest(output).is_ok_and(|checksum| receipt.checksum == checksum)
            },
        ),
    )
}

pub(super) fn write_output_receipt(root: &Path, output: &super::OverlayDocument) -> Result<()> {
    atomic_write_json(
        &root.join("materialized-output-v1.json"),
        &OutputReceipt {
            schema: CACHE_SCHEMA.to_owned(),
            revision: output.overlay_revision.clone(),
            checksum: digest(output)?,
        },
    )
}

pub(super) fn load_catalog_feed(
    home: &Path,
    repo_id: &str,
    root: &Path,
    rebuild: bool,
) -> Result<(Vec<OverlayFeedItem>, OverlayBuildStats)> {
    let before = snapshot(home, repo_id)?;
    let mut stats = OverlayBuildStats::default();
    let feed_path = root.join("catalog-feed-v1.json");
    let mut cacheable = true;
    for row in &before.rows {
        match &row.state {
            SourceState::Missing => report_skip(&row.entry, "source file is missing"),
            SourceState::Unavailable { reason } => {
                cacheable = false;
                report_skip(&row.entry, reason);
            }
            SourceState::Ready { .. } => {}
        }
    }
    if !rebuild
        && cacheable
        && let Some(saved) = read_json::<FeedCache>(root, &feed_path)?
        && saved.schema == CACHE_SCHEMA
        && saved.key == before.key
        && saved.checksum == digest(&(&saved.items, &saved.coverage_notes, &saved.scope_receipts))?
        && feed_scope_receipts_are_current(&before, &saved.scope_receipts)?
    {
        ensure_unchanged(&before, &snapshot(home, repo_id)?)?;
        if !feed_scope_receipts_are_current(&before, &saved.scope_receipts)? {
            bail!("overlay repository layout changed during its feed cache read");
        }
        prune_obsolete_source_slots(root, &before)?;
        stats.feed_cache_hit = true;
        stats.source_sessions_reused = before
            .rows
            .iter()
            .filter(|row| matches!(row.state, SourceState::Ready { .. }))
            .count();
        for note in saved.coverage_notes {
            eprintln!("overlay: {note}");
        }
        return Ok((saved.items, stats));
    }

    let mut conversations = Vec::new();
    let mut coverage_notes = Vec::new();
    let mut scope_receipts = Vec::new();
    let mut source_scope_validator = crate::source_index::ConversationScopeValidator::default();
    for row in &before.rows {
        let SourceState::Ready {
            path, fingerprint, ..
        } = &row.state
        else {
            continue;
        };
        let source_generation = SourceGeneration::capture(fingerprint);
        let key = digest(&(&before.policy, row))?;
        // Provenance binds the slot to this build's policy, catalog row, and
        // resolved path. A later busy read may reuse the slot only when this
        // matches, so a fingerprint change cannot smuggle in frames from an
        // older ignore policy or a different path.
        let provenance = frame_provenance(&before.policy, &row.entry, path)?;
        // One replaceable slot per catalog source identity, not one permanent
        // file for each append. A changed row cannot reuse the previous key.
        let slot = digest(&(
            &row.entry.agent,
            &row.entry.session_id,
            &row.entry.source_path,
        ))?;
        let source_cache = root.join(format!("catalog-source-v1-{slot}.json"));
        let saved = if rebuild {
            None
        } else {
            read_json::<ConversationCache>(root, &source_cache)?
        };
        let (frames, scope, coverage, scope_receipt) = if let Some(saved) = saved
            && saved.schema == CACHE_SCHEMA
            && saved.key == key
            && saved
                .provenance
                .as_ref()
                .is_none_or(|saved_provenance| saved_provenance == &provenance)
            && saved.coverage.cacheable()
            && saved.checksum == cached_conversation_checksum(&saved)?
            && source_scope_validator.is_current(&row.entry, &saved.scope_receipt)
        {
            stats.source_sessions_reused += 1;
            (
                saved.frames,
                saved.scope,
                saved.coverage,
                saved.scope_receipt,
            )
        } else {
            stats.source_sessions_parsed += 1;
            let read = crate::source_index::read_catalog_conversation_checked_with_scope_receipt_at(
                home, &row.entry,
            );
            #[cfg(test)]
            tests::after_source_read(&row.entry);
            // Even a parser failure must not hide a source changing underneath
            // us. Re-stat after the read before using or persisting its frames.
            let allow = source_allowlist(home);
            let after = source_state(&allow, &row.entry.source_path);
            if restated_ready_source(&row.state, &after, &row.entry.source_path)? {
                // A live event-log append must not fail every other session's
                // claims. The re-stat stayed on the same file, did not shrink
                // it, and left workspace and WAL evidence unchanged. Serve the
                // last complete read when that slot shares this policy,
                // catalog row, and path, and its recorded generation is still
                // a prefix of the live file with the same sidecars. Keep the
                // feed out of the cache so the next run reads the source
                // fresh. Without such a slot, skip the source.
                cacheable = false;
                let SourceState::Ready {
                    fingerprint: live, ..
                } = &after
                else {
                    bail!(
                        "overlay source is no longer readable at its approved path: {}",
                        row.entry.source_path
                    );
                };
                let fallback = if rebuild {
                    None
                } else {
                    read_json::<ConversationCache>(root, &source_cache)?.filter(|saved| {
                        fallback_slot_matches(
                            saved,
                            &provenance,
                            live,
                            &row.entry,
                            &mut source_scope_validator,
                        )
                        .unwrap_or(false)
                    })
                };
                let note = format!(
                    "busy_source source_ref={} writer still active; {}; feed not cached",
                    diagnostic_source_ref(&row.entry),
                    if fallback.is_some() {
                        "served its last complete read"
                    } else {
                        "no usable complete read, skipped"
                    }
                );
                eprintln!("overlay: {note}");
                coverage_notes.push(note);
                let Some(saved) = fallback else {
                    continue;
                };
                (
                    saved.frames,
                    saved.scope,
                    saved.coverage,
                    saved.scope_receipt,
                )
            } else {
                match read {
                    Ok((read_path, frames, scope, coverage, scope_receipt)) => {
                        if read_path != *path {
                            bail!("overlay source changed resolved path during read");
                        }
                        if !crate::source_index::conversation_scope_receipt_is_current(
                            &row.entry,
                            &scope_receipt,
                        ) {
                            bail!("overlay repository layout changed during its source read");
                        }
                        // Scope is the session's checkout report. Coverage is the
                        // parser's, and a partial or time-inferred read must not
                        // become a trusted warm slot.
                        if coverage.cacheable() {
                            atomic_write_json(
                                &source_cache,
                                &ConversationCache {
                                    schema: CACHE_SCHEMA.to_owned(),
                                    key,
                                    checksum: conversation_cache_checksum(
                                        &frames,
                                        &scope,
                                        &coverage,
                                        &scope_receipt,
                                        Some(&provenance),
                                        Some(&source_generation),
                                    )?,
                                    frames: frames.clone(),
                                    scope: scope.clone(),
                                    coverage: coverage.clone(),
                                    scope_receipt: scope_receipt.clone(),
                                    provenance: Some(provenance),
                                    source_generation: Some(source_generation),
                                },
                            )?;
                        } else {
                            cacheable = false;
                            report_skip(
                                &row.entry,
                                "partial parser coverage; current claims are not cached",
                            );
                        }
                        (frames, scope, coverage, scope_receipt)
                    }
                    Err(error) => {
                        cacheable = false;
                        report_skip(&row.entry, &format!("{error:#}"));
                        continue;
                    }
                }
            }
        };
        if let ConversationCoverage::BoundedProjection { skipped_records } = coverage {
            let note = format!(
                "bounded_projection source_ref={} skipped_oversized_records={skipped_records}; cached coverage is not CompleteVisible",
                diagnostic_source_ref(&row.entry)
            );
            eprintln!("overlay: {note}");
            coverage_notes.push(note);
        }
        scope_receipts.push((source_slot_name(row)?, scope_receipt));
        conversations.push((row.entry.clone(), path.clone(), frames, scope));
    }
    let records =
        crate::intents::extract_overlay_intents_from_conversations(repo_id, &conversations)?;
    let items = deduplicated_catalog_feed(records, repo_id);
    ensure_catalog_unchanged(&before, &snapshot(home, repo_id)?)?;
    let mut final_scope_validator = crate::source_index::ConversationScopeValidator::default();
    if conversations
        .iter()
        .zip(&scope_receipts)
        .any(|((entry, ..), (_, receipt))| !final_scope_validator.is_current(entry, receipt))
    {
        bail!("overlay repository layout changed during its feed construction");
    }
    if cacheable {
        atomic_write_json(
            &feed_path,
            &FeedCache {
                schema: CACHE_SCHEMA.to_owned(),
                key: before.key.clone(),
                checksum: digest(&(&items, &coverage_notes, &scope_receipts))?,
                items: items.clone(),
                coverage_notes,
                scope_receipts,
            },
        )?;
        // Only an atomically published, complete/cacheable feed authorizes
        // retirement of no-longer-selected private conversation slots.
        prune_obsolete_source_slots(root, &before)?;
    }
    Ok((items, stats))
}

fn feed_scope_receipts_are_current(
    snapshot: &Snapshot,
    receipts: &[(String, crate::source_index::ConversationScopeReceipt)],
) -> Result<bool> {
    let mut scope_validator = crate::source_index::ConversationScopeValidator::default();
    let mut ready_rows = snapshot
        .rows
        .iter()
        .filter(|row| matches!(row.state, SourceState::Ready { .. }));
    for (source_slot, receipt) in receipts {
        let Some(row) = ready_rows.next() else {
            return Ok(false);
        };
        if *source_slot != source_slot_name(row)?
            || !scope_validator.is_current(&row.entry, receipt)
        {
            return Ok(false);
        }
    }
    Ok(ready_rows.next().is_none())
}

fn snapshot(home: &Path, repo_id: &str) -> Result<Snapshot> {
    let policy = source_policy(home, repo_id)?;
    let allow = source_allowlist(home);
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid Unix epoch");
    let mut rows = Vec::new();
    for entry in crate::catalog::read_entries_at(home)? {
        let Some(project) = &entry.project else {
            continue;
        };
        let (org, repo) = project.split_once('/').unwrap_or(("", project));
        if !crate::legacy_archive::project_filter_matches(org, repo, repo_id) {
            continue;
        }
        if entry
            .date
            .as_deref()
            .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
            .is_some_and(|date| date < epoch)
        {
            continue;
        }
        let state = source_state(&allow, &entry.source_path);
        rows.push(SourceRow { entry, state });
    }
    // Preserve catalog order: global cap/dedup tie behavior belongs to intents.
    let key = digest(&(&policy, &rows))?;
    Ok(Snapshot { policy, key, rows })
}

fn source_policy(home: &Path, repo_id: &str) -> Result<String> {
    let user_home = crate::os_user_home().unwrap_or_else(|| home.to_path_buf());
    let allow = SourceAllowlist::for_operator(&user_home, home);
    let ignore = crate::legacy_archive::load_repo_path_ignore(home, &user_home)?;
    let roots = allow
        .roots()
        .iter()
        .map(|root| (root, root.canonicalize().ok()))
        .collect::<Vec<_>>();
    digest(&(
        CACHE_SCHEMA,
        env!("CARGO_PKG_VERSION"),
        option_env!("AICX_GIT_COMMIT"),
        crate::source_index::SIGNAL_FILTER_VERSION,
        home,
        repo_id,
        roots,
        ignore.fingerprint(),
    ))
}

fn source_allowlist(home: &Path) -> SourceAllowlist {
    SourceAllowlist::for_operator(
        &crate::os_user_home().unwrap_or_else(|| home.to_path_buf()),
        home,
    )
}

fn source_state(allow: &SourceAllowlist, source: &str) -> SourceState {
    match ready_source(allow, Path::new(source)) {
        Ok((path, fingerprint)) => SourceState::Ready {
            path,
            fingerprint: Box::new(fingerprint),
        },
        Err(_) if missing_allowed_source(allow, Path::new(source)) => SourceState::Missing,
        Err(error) => SourceState::Unavailable {
            reason: format!("{error:#}"),
        },
    }
}

fn ready_source(allow: &SourceAllowlist, source: &Path) -> Result<(PathBuf, SourceFingerprint)> {
    let mut append = None;
    for attempt in 0..IDENTITY_CHECK_ATTEMPTS {
        match observe_ready_source(allow, source)? {
            ReadySample::Stable(found) => return Ok(found),
            ReadySample::Append(found) => {
                append = Some(found);
                if attempt + 1 == IDENTITY_CHECK_ATTEMPTS {
                    return Ok(append.expect("append sample"));
                }
            }
        }
    }
    append.context("overlay source changed while checking its identity")
}

enum ReadySample {
    /// Both identity samples matched.
    Stable((PathBuf, SourceFingerprint)),
    /// The second sample is a longer file of the same identity, with the
    /// same workspace and WAL evidence. A live append, not an access failure.
    Append((PathBuf, SourceFingerprint)),
}

fn observe_ready_source(allow: &SourceAllowlist, source: &Path) -> Result<ReadySample> {
    let path = allow.resolve_file(source)?;
    // Opening without reading proves current readability; stat alone cannot
    // detect ACL/permission failures and must not authorize stale claims.
    let file = allow.open_file(source)?;
    let metadata = file.metadata()?;
    let opened = fingerprint(&metadata)?;
    let bundle = crate::session_catalog::source_bundle_fingerprint(&path)?.bundle_fingerprint;
    let workspace_sidecar = workspace_sidecar_evidence(&path);
    let wal_sidecar = wal_sidecar_evidence(&path);
    // Non-Unix metadata APIs do not expose the same cheap inode/ctime
    // guarantee. Be conservative: hash bytes with bounded memory rather than
    // trusting a same-size edit whose mtime was restored. Still no reparse.
    #[cfg(not(unix))]
    let content_digest = {
        use std::io::Read;
        let mut file = file;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        hasher.finalize()
    };
    #[cfg(test)]
    tests::during_identity_check(&path);
    let live_path = allow.resolve_file(source)?;
    if path != live_path {
        bail!("overlay source changed while checking its identity");
    }
    let live_metadata = fs::metadata(&live_path)?;
    let live_fingerprint = fingerprint(&live_metadata)?;
    let live_bundle =
        crate::session_catalog::source_bundle_fingerprint(&live_path)?.bundle_fingerprint;
    let live_workspace = workspace_sidecar_evidence(&live_path);
    let live_wal = wal_sidecar_evidence(&live_path);
    let mut first = opened;
    first.workspace_sidecar = workspace_sidecar.clone();
    first.wal_sidecar = wal_sidecar.clone();
    let mut live = live_fingerprint;
    live.bundle_fingerprint = live_bundle.clone();
    live.workspace_sidecar = live_workspace;
    live.wal_sidecar = live_wal;
    if first.workspace_sidecar == live.workspace_sidecar
        && first.wal_sidecar == live.wal_sidecar
        && live.len > first.len
        && source_identity(&first) == source_identity(&live)
    {
        // The mixed bundle digest also covers the event file's length, so an
        // append changes it. Sidecar equality is the companion check.
        return Ok(ReadySample::Append((path, live)));
    }
    if fingerprint_metadata_changed(&first, &live)
        || bundle != live_bundle
        || first.workspace_sidecar != live.workspace_sidecar
        || first.wal_sidecar != live.wal_sidecar
    {
        bail!("overlay source changed while checking its identity");
    }
    #[cfg(not(unix))]
    let first = {
        let mut first = first;
        for bytes in content_digest.chunks_exact(8) {
            first
                .platform_identity
                .push(u64::from_le_bytes(bytes.try_into()?));
        }
        first
    };
    let mut fingerprint = first;
    fingerprint.bundle_fingerprint = bundle;
    fingerprint.workspace_sidecar = workspace_sidecar;
    fingerprint.wal_sidecar = wal_sidecar;
    Ok(ReadySample::Stable((path, fingerprint)))
}

/// Metadata words only. Sidecars are compared separately, and `len` growth is
/// an append rather than a new identity.
fn fingerprint_metadata_changed(first: &SourceFingerprint, live: &SourceFingerprint) -> bool {
    first.len != live.len
        || first.modified_ns != live.modified_ns
        || first.created_ns != live.created_ns
        || first.platform_identity != live.platform_identity
}

/// Content digest of Copilot `workspace.yaml`, independent of the event
/// file's length. `None` means this path is not a Copilot events file.
/// `"absent"` is a recorded missing sidecar, so removal is not continuity.
fn workspace_sidecar_evidence(path: &Path) -> Option<String> {
    if !crate::session_catalog::is_copilot_source_file(path) {
        return None;
    }
    let Some(sidecar) = path.parent().map(|parent| parent.join("workspace.yaml")) else {
        return Some("absent".to_owned());
    };
    let Ok(metadata) = fs::symlink_metadata(&sidecar) else {
        return Some("absent".to_owned());
    };
    if !metadata.is_file() {
        return Some("absent".to_owned());
    }
    let mut hasher = Sha256::new();
    hasher.update(b"copilot-workspace.yaml\0");
    hasher.update(metadata.len().to_le_bytes());
    let limit = crate::session_catalog::MAX_HEADER_BYTES as u64;
    if metadata.len() > limit {
        hasher.update(b"oversized\0");
        for word in file_identity(&metadata) {
            hasher.update(word.to_le_bytes());
        }
    } else {
        match read_bounded_regular(&sidecar, limit) {
            Ok(bytes) => {
                hasher.update(b"content\0");
                hasher.update(&bytes);
            }
            Err(_) => hasher.update(b"unreadable\0"),
        }
    }
    Some(hex::encode(hasher.finalize()))
}

/// Antigravity `.db-wal` identity, length, header, and frame-header digest.
/// `None` means this path is not an Antigravity database. A missing WAL is
/// `present: false`, so appearance and removal both break continuity. The
/// header catches a `wal_checkpoint(RESTART)` that overwrites the file in
/// place. The frame digest catches the next commit, which can rewrite a page
/// inside that same allocation.
fn wal_sidecar_evidence(path: &Path) -> Option<WalSidecar> {
    if !crate::session_catalog::is_agy_source_file(path) {
        return None;
    }
    let wal = path.with_extension("db-wal");
    match fs::symlink_metadata(&wal) {
        Ok(metadata) if metadata.is_file() => Some(WalSidecar {
            present: true,
            len: metadata.len(),
            identity: file_identity(&metadata),
            header: Some(wal_header_evidence(&wal)),
            frames: Some(wal_frame_header_digest(&wal)),
        }),
        _ => Some(WalSidecar {
            present: false,
            len: 0,
            identity: Vec::new(),
            header: None,
            frames: None,
        }),
    }
}

fn wal_header_evidence(wal: &Path) -> String {
    match read_bounded_regular(wal, WAL_HEADER_BYTES) {
        Ok(bytes) if bytes.is_empty() => "empty".to_owned(),
        Ok(bytes) => hex::encode(bytes),
        Err(_) => "unreadable".to_owned(),
    }
}

/// Hash of every 24-byte WAL frame header, in order. Page bodies are skipped.
/// A truncated trailing frame is marked so it cannot match a later complete
/// read. An unreadable or short file, or a page size SQLite would reject, is
/// its own digest and cannot match a later good read.
fn wal_frame_header_digest(wal: &Path) -> String {
    use std::io::{BufReader, Read};
    let Ok(file) = crate::sanitize::open_file_validated(wal) else {
        return "unreadable".to_owned();
    };
    let mut reader = BufReader::new(file);
    let mut header = [0u8; WAL_HEADER_BYTES as usize];
    if reader.read_exact(&mut header).is_err() {
        return "short".to_owned();
    }
    let mut page_size = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as u64;
    if page_size == 1 {
        page_size = 65536;
    }
    if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
        return "invalid-page".to_owned();
    }
    let mut hasher = Sha256::new();
    hasher.update(b"wal-frame-headers.v1\0");
    let mut frame_header = [0u8; WAL_FRAME_HEADER_BYTES];
    let mut page = vec![0u8; page_size as usize];
    loop {
        if reader.read_exact(&mut frame_header).is_err() {
            break;
        }
        hasher.update(frame_header);
        if reader.read_exact(&mut page).is_err() {
            hasher.update(b"truncated\0");
            break;
        }
    }
    hex::encode(hasher.finalize())
}

fn read_bounded_regular(path: &Path, limit: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = crate::sanitize::open_file_validated(path)?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Device and inode on Unix, creation time on Windows. ctime and mtime move
/// on append and must not be part of sidecar identity.
fn file_identity(metadata: &fs::Metadata) -> Vec<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        vec![metadata.dev(), metadata.ino()]
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        vec![metadata.creation_time()]
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        Vec::new()
    }
}

fn fingerprint(metadata: &fs::Metadata) -> Result<SourceFingerprint> {
    if !metadata.is_file() {
        bail!("overlay source is not a regular file");
    }
    #[cfg(unix)]
    let platform_identity = {
        use std::os::unix::fs::MetadataExt;
        vec![
            metadata.dev(),
            metadata.ino(),
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
            metadata.mode() as u64,
            metadata.uid() as u64,
            metadata.gid() as u64,
        ]
    };
    #[cfg(windows)]
    let platform_identity = {
        use std::os::windows::fs::MetadataExt;
        vec![
            metadata.creation_time(),
            metadata.last_write_time(),
            metadata.file_attributes() as u64,
        ]
    };
    #[cfg(not(any(unix, windows)))]
    let platform_identity = Vec::new();
    Ok(SourceFingerprint {
        len: metadata.len(),
        modified_ns: metadata.modified()?.duration_since(UNIX_EPOCH)?.as_nanos(),
        created_ns: metadata
            .created()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|time| time.as_nanos()),
        platform_identity,
        bundle_fingerprint: None,
        workspace_sidecar: None,
        wal_sidecar: None,
    })
}

/// Only stable absence under a proven approved parent is reusable. A dangling
/// symlink, permission error, or unknown outside-root path is NOT cached absence.
fn missing_allowed_source(allow: &SourceAllowlist, path: &Path) -> bool {
    if path
        .components()
        .any(|part| matches!(part, Component::ParentDir))
        || path
            .to_string_lossy()
            .split(['/', '\\'])
            .any(|part| part == "..")
    {
        return false;
    }
    if !matches!(fs::symlink_metadata(path), Err(ref error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return false;
    }
    let mut parent = path.parent();
    while let Some(candidate) = parent {
        match candidate.canonicalize() {
            Ok(canonical) => {
                return allow.roots().iter().any(|root| {
                    root.canonicalize()
                        .is_ok_and(|root| canonical.starts_with(root))
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parent = candidate.parent()
            }
            Err(_) => return false,
        }
    }
    false
}

fn frame_provenance(policy: &str, entry: &CatalogEntry, path: &Path) -> Result<String> {
    digest(&(policy, entry, path))
}

impl SourceGeneration {
    fn capture(fingerprint: &SourceFingerprint) -> Self {
        Self {
            len: fingerprint.len,
            identity: source_identity(fingerprint).to_vec(),
            workspace: fingerprint.workspace_sidecar.clone(),
            wal: fingerprint.wal_sidecar.clone(),
            modified_ns: Some(fingerprint.modified_ns),
            created_ns: fingerprint.created_ns,
            platform_identity: Some(fingerprint.platform_identity.clone()),
        }
    }

    fn continues_into(&self, live: &SourceFingerprint) -> bool {
        self.file_continues(live)
            && self.workspace == live.workspace_sidecar
            && self.wal == live.wal_sidecar
    }

    /// Growth keeps the inode. An equal length is the same bytes only when
    /// mtime, birth time, and the full platform identity still match. A slot
    /// that never recorded that metadata fails the equal-length case.
    fn file_continues(&self, live: &SourceFingerprint) -> bool {
        live.len >= self.len
            && self.identity == source_identity(live)
            && (live.len > self.len || self.same_length_unchanged(live))
    }

    fn same_length_unchanged(&self, live: &SourceFingerprint) -> bool {
        self.modified_ns == Some(live.modified_ns)
            && self.created_ns == live.created_ns
            && self.platform_identity.as_deref() == Some(live.platform_identity.as_slice())
    }
}

/// Device and inode on Unix, creation time on Windows. An append updates
/// ctime or last-write time and must not look like a new file.
fn source_identity(fingerprint: &SourceFingerprint) -> &[u64] {
    let words = &fingerprint.platform_identity;
    #[cfg(unix)]
    let width = 2;
    #[cfg(windows)]
    let width = 1;
    #[cfg(not(any(unix, windows)))]
    let width = words.len();
    &words[..width.min(words.len())]
}

/// A longer file of the same identity is an append. A same-length file is the
/// same bytes only when mtime, birth time, and the full platform identity
/// (ctime included) are unchanged.
///
/// Residual: a rewrite of an earlier prefix followed by a further append still
/// looks like growth. The prefix is not hashed. A same-length rewrite in the
/// same timestamp tick as the previous write does not move mtime or ctime.
fn file_prefix_continues(recorded: &SourceFingerprint, live: &SourceFingerprint) -> bool {
    live.len >= recorded.len
        && source_identity(recorded) == source_identity(live)
        && (live.len > recorded.len || same_length_unchanged(recorded, live))
}

fn same_length_unchanged(recorded: &SourceFingerprint, live: &SourceFingerprint) -> bool {
    recorded.modified_ns == live.modified_ns
        && recorded.created_ns == live.created_ns
        && recorded.platform_identity == live.platform_identity
}

/// Event-log growth is continuous. A same-length edit is not. A Copilot
/// workspace edit or removal is not, and neither is any change to an
/// Antigravity `.db-wal`: a WAL frame can rewrite pages without touching the
/// main database, including a second commit that keeps the 32-byte header.
fn fingerprint_continues(recorded: &SourceFingerprint, live: &SourceFingerprint) -> bool {
    file_prefix_continues(recorded, live)
        && recorded.workspace_sidecar == live.workspace_sidecar
        && recorded.wal_sidecar == live.wal_sidecar
}

fn sidecar_changed(recorded: &SourceFingerprint, live: &SourceFingerprint) -> bool {
    file_prefix_continues(recorded, live)
        && (recorded.workspace_sidecar != live.workspace_sidecar
            || recorded.wal_sidecar != live.wal_sidecar)
}

fn conversation_cache_checksum(
    frames: &[TimelineEntry],
    scope: &ScopeReport,
    coverage: &ConversationCoverage,
    scope_receipt: &crate::source_index::ConversationScopeReceipt,
    provenance: Option<&str>,
    generation: Option<&SourceGeneration>,
) -> Result<String> {
    match (provenance, generation) {
        (Some(provenance), Some(generation)) => digest(&(
            frames,
            scope,
            coverage,
            scope_receipt,
            provenance,
            generation,
        )),
        (Some(provenance), None) => digest(&(frames, scope, coverage, scope_receipt, provenance)),
        (None, Some(generation)) => digest(&(frames, scope, coverage, scope_receipt, generation)),
        (None, None) => digest(&(frames, scope, coverage, scope_receipt)),
    }
}

fn cached_conversation_checksum(saved: &ConversationCache) -> Result<String> {
    conversation_cache_checksum(
        &saved.frames,
        &saved.scope,
        &saved.coverage,
        &saved.scope_receipt,
        saved.provenance.as_deref(),
        saved.source_generation.as_ref(),
    )
}

/// Common integrity checks for a source slot. The caller decides whether the
/// slot's key or its provenance must match this build. Fallback also requires
/// the slot's recorded generation to still be a prefix of `live`, and a
/// parser-confirmed closed scope window. `None` (a slot from before that
/// proof existed) is not proof, so those slots are not reused.
fn fallback_slot_matches(
    saved: &ConversationCache,
    provenance: &str,
    live: &SourceFingerprint,
    entry: &CatalogEntry,
    scope_validator: &mut crate::source_index::ConversationScopeValidator,
) -> Result<bool> {
    Ok(saved.schema == CACHE_SCHEMA
        && saved.coverage.cacheable()
        && saved.provenance.as_deref() == Some(provenance)
        && saved
            .source_generation
            .as_ref()
            .is_some_and(|generation| generation.continues_into(live))
        && saved.scope_receipt.scope_windows_closed == Some(true)
        && saved.checksum == cached_conversation_checksum(saved)?
        && scope_validator.is_current(entry, &saved.scope_receipt))
}

/// Re-stat of a source that was readable at the start of the build.
///
/// `Ok(true)` means the same file is still readable and only grew: a live
/// append of the event stream, with workspace and WAL evidence unchanged.
/// `Ok(false)` means the re-stat matches the opening state. A shorter file,
/// a new device/inode, or a same-length edit (mtime or ctime moved) is a
/// truncation or replacement. A workspace edit or removal, or any `.db-wal`
/// identity, length, header, or frame-header change, is a sidecar change.
/// A missing file, a permission or allowlist failure, or a different
/// resolved path is not an append either.
fn restated_ready_source(before: &SourceState, after: &SourceState, source: &str) -> Result<bool> {
    match (before, after) {
        (
            SourceState::Ready {
                path: was,
                fingerprint: was_fp,
            },
            SourceState::Ready {
                path: now,
                fingerprint: now_fp,
            },
        ) if was == now && fingerprint_continues(was_fp, now_fp) => Ok(before != after),
        (
            SourceState::Ready {
                path: was,
                fingerprint: was_fp,
            },
            SourceState::Ready {
                path: now,
                fingerprint: now_fp,
            },
        ) if was == now && sidecar_changed(was_fp, now_fp) => {
            bail!("overlay source sidecar changed during read: {source}");
        }
        (SourceState::Ready { path: was, .. }, SourceState::Ready { path: now, .. })
            if was == now =>
        {
            bail!("overlay source was truncated or replaced during read: {source}");
        }
        (SourceState::Ready { .. }, SourceState::Ready { .. }) => {
            bail!("overlay source changed resolved path during read: {source}");
        }
        (SourceState::Ready { .. }, _) => {
            bail!("overlay source is no longer readable at its approved path: {source}");
        }
        _ => Ok(false),
    }
}

fn ensure_unchanged(before: &Snapshot, after: &Snapshot) -> Result<()> {
    if before.key != after.key {
        bail!(
            "overlay catalog, source, or policy changed during build; retry after the writer settles"
        );
    }
    Ok(())
}

/// The closing check of a feed build. A live append may change a source
/// fingerprint after its read when the event file is still the same
/// generation and at least as long as the bytes already read, and its
/// workspace and WAL evidence are unchanged. Availability, the resolved
/// path, truncation, replacement, a workspace edit or removal, and any
/// `.db-wal` change are not appends. Policy and catalog rows must still be
/// identical, because no per-source check covers the selection itself.
///
/// Comparing every fingerprint word here made a build over many live
/// sessions fail without end: a full-history build takes minutes, and some
/// active conversation always grows in that window.
fn ensure_catalog_unchanged(before: &Snapshot, after: &Snapshot) -> Result<()> {
    let selection_unchanged = before.policy == after.policy
        && before.rows.len() == after.rows.len()
        && before
            .rows
            .iter()
            .zip(&after.rows)
            .all(|(was, now)| was.entry == now.entry);
    if !selection_unchanged {
        bail!("overlay catalog or policy changed during build; retry after the catalog settles");
    }
    for (was, now) in before.rows.iter().zip(&after.rows) {
        match source_publication(&was.state, &now.state) {
            SourcePublication::Publish => {}
            SourcePublication::Lost => bail!(
                "overlay source became unreadable or changed resolved path during build; retry after it settles"
            ),
            SourcePublication::Replaced => bail!(
                "overlay source was truncated or replaced during build; retry after it settles"
            ),
            SourcePublication::SidecarChanged => {
                bail!("overlay source sidecar changed during build; retry after it settles")
            }
        }
    }
    Ok(())
}

enum SourcePublication {
    Publish,
    Lost,
    Replaced,
    SidecarChanged,
}

/// Frames were taken from a source that was readable at `before`. Publishing
/// them requires that source to still be readable at the same resolved path,
/// on the same device and inode (creation time on Windows), and at least as
/// long as the read, with the same workspace digest and the same `.db-wal`
/// identity, length, and header. A source that was not readable contributed
/// no frames.
fn source_publication(before: &SourceState, after: &SourceState) -> SourcePublication {
    match (before, after) {
        (SourceState::Missing | SourceState::Unavailable { .. }, _) => SourcePublication::Publish,
        (
            SourceState::Ready {
                path: was,
                fingerprint: was_fp,
            },
            SourceState::Ready {
                path: now,
                fingerprint: now_fp,
            },
        ) if was == now && fingerprint_continues(was_fp, now_fp) => SourcePublication::Publish,
        (
            SourceState::Ready {
                path: was,
                fingerprint: was_fp,
            },
            SourceState::Ready {
                path: now,
                fingerprint: now_fp,
            },
        ) if was == now && sidecar_changed(was_fp, now_fp) => SourcePublication::SidecarChanged,
        (SourceState::Ready { path: was, .. }, SourceState::Ready { path: now, .. })
            if was == now =>
        {
            SourcePublication::Replaced
        }
        (SourceState::Ready { .. }, _) => SourcePublication::Lost,
    }
}

pub(super) fn claim_cache_owner(root: &Path, home: &Path, repo_id: &str) -> Result<()> {
    let lock_path = root.join("catalog-cache-owner.lock");
    validate_cache_path(root, &lock_path)?;
    let holder_path = lock_path.with_file_name("catalog-cache-owner.lock.holder");
    validate_cache_path(root, &holder_path)?;
    let expected = expected_cache_owner(home, repo_id)?;
    // An established owner is immutable for this namespace. Check it while
    // holding a shared lock; readers must not rewrite exclusive holder
    // diagnostics and fsync the lock for every source-cache lookup.
    let reader_lock =
        crate::locks::acquire_shared(&lock_path).context("wait for overlay cache owner check")?;
    if existing_cache_owner_matches(root, &expected)? {
        return Ok(());
    }
    drop(reader_lock);
    let owner_lock = crate::locks::acquire_exclusive(&lock_path)
        .context("wait for overlay cache owner claim")?;
    let result = ensure_cache_owner(root, home, repo_id);
    drop(owner_lock);
    result
}

fn expected_cache_owner(home: &Path, repo_id: &str) -> Result<CacheOwner> {
    let canonical_home = home
        .canonicalize()
        .with_context(|| format!("canonicalize AICX home {}", home.display()))?;
    Ok(CacheOwner {
        schema: CACHE_OWNER_SCHEMA.to_owned(),
        repo_id: repo_id.to_owned(),
        canonical_home_digest: digest(&(
            CACHE_OWNER_SCHEMA,
            canonical_home.to_string_lossy().as_ref(),
        ))?,
    })
}

fn existing_cache_owner_matches(root: &Path, expected: &CacheOwner) -> Result<bool> {
    let marker = root.join("catalog-cache-owner-v1.json");
    if let Some(actual) = read_json_strict::<CacheOwner>(root, &marker, "cache-owner")? {
        if &actual != expected {
            bail!(
                "overlay catalog cache owner mismatch under {}; refusing source-cache reads, writes, or cleanup",
                root.display()
            );
        }
        return Ok(true);
    }
    Ok(false)
}

fn ensure_cache_owner(root: &Path, home: &Path, repo_id: &str) -> Result<()> {
    let expected = expected_cache_owner(home, repo_id)?;
    if existing_cache_owner_matches(root, &expected)? {
        return Ok(());
    }
    if directory_has_source_slot_name(root)? {
        bail!(
            "overlay source cache slots under {} have no valid owner marker; refusing adoption or cleanup",
            root.display()
        );
    }
    atomic_write_json(&root.join("catalog-cache-owner-v1.json"), &expected)
}

fn directory_has_source_slot_name(root: &Path) -> Result<bool> {
    for entry in super::read_dir_rebuilt_under_base(root, root)
        .with_context(|| format!("scan overlay cache ownership under {}", root.display()))?
    {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(is_source_slot_name) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Remove only obsolete private conversation slots. Public overlay revisions,
/// identity indexes, locks, unknown files, directories and symlinks are outside
/// this cleanup contract.
fn prune_obsolete_source_slots(root: &Path, snapshot: &Snapshot) -> Result<()> {
    let active = snapshot
        .rows
        .iter()
        .filter(|row| matches!(row.state, SourceState::Ready { .. }))
        .map(source_slot_name)
        .collect::<Result<std::collections::BTreeSet<_>>>()?;
    let mut errors = Vec::new();
    for entry in super::read_dir_rebuilt_under_base(root, root)
        .with_context(|| format!("scan overlay source slots under {}", root.display()))?
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(format!("read directory entry: {error}"));
                continue;
            }
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_source_slot_name(&name) || active.contains(&name) {
            continue;
        }
        let path = entry.path();
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                if let Err(error) = fs::remove_file(&path) {
                    errors.push(format!("{}: {error}", path.display()));
                }
            }
            Ok(_) => {}
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }
    if !errors.is_empty() {
        bail!(
            "failed to prune {} obsolete overlay source cache slot(s): {}",
            errors.len(),
            errors.join("; ")
        );
    }
    Ok(())
}

/// Prune superseded `ov1:*.json` output snapshots after a new materialized
/// document and its `materialized-output-v1.json` receipt are durably
/// committed. Only immediate, regular, non-symlink `ov1:*.json` files other
/// than `output.overlay_revision` are removed, and only when the cache owner
/// marker and output receipt both verify.
pub(super) fn prune_superseded_outputs(
    root: &Path,
    home: &Path,
    repo_id: &str,
    output: &super::OverlayDocument,
) -> Result<usize> {
    let root_meta = fs::symlink_metadata(root)
        .with_context(|| format!("inspect overlay index root {}", root.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        bail!(
            "overlay index root must be a regular non-symlink directory: {}",
            root.display()
        );
    }
    let expected_owner = expected_cache_owner(home, repo_id)?;
    if !existing_cache_owner_matches(root, &expected_owner)? {
        bail!(
            "overlay cache under {} has no valid owner marker; refusing output cleanup",
            root.display()
        );
    }
    if !output_has_receipt(root, output)? {
        bail!(
            "overlay materialized output receipt missing or mismatched under {}; refusing output cleanup",
            root.display()
        );
    }
    let keep_name = format!("{}.json", output.overlay_revision);
    if !is_overlay_output_filename(&keep_name) {
        bail!(
            "invalid overlay revision filename '{}'; refusing output cleanup",
            keep_name
        );
    }
    let keep_path = root.join(&keep_name);
    validate_cache_path(root, &keep_path)?;
    match fs::symlink_metadata(&keep_path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        Ok(_) => bail!(
            "kept overlay output {} must be a regular non-symlink file",
            keep_path.display()
        ),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "kept overlay output {} missing before cleanup",
                    keep_path.display()
                )
            });
        }
    }

    let mut pruned = 0usize;
    let mut errors = Vec::new();
    for entry in super::read_dir_rebuilt_under_base(root, root)
        .with_context(|| format!("scan overlay outputs under {}", root.display()))?
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(format!("read directory entry: {error}"));
                continue;
            }
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_overlay_output_filename(&name) || name == keep_name {
            continue;
        }
        let path = entry.path();
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                match fs::remove_file(&path) {
                    Ok(()) => pruned += 1,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => errors.push(format!("{}: {error}", path.display())),
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }
    if !errors.is_empty() {
        bail!(
            "failed to prune {} superseded overlay output(s): {}",
            errors.len(),
            errors.join("; ")
        );
    }
    Ok(pruned)
}

#[derive(Debug, Default, Clone)]
pub(crate) struct OverlayCacheAudit {
    pub(crate) buckets_scanned: usize,
    pub(crate) stale_buckets: usize,
    pub(crate) stale_files: usize,
    pub(crate) stale_bytes: u64,
    pub(crate) skipped_buckets: usize,
    pub(crate) budget_exhausted: bool,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct OverlayCachePruneReport {
    pub(crate) buckets_cleaned: usize,
    pub(crate) removed_files: usize,
    pub(crate) reclaimed_bytes: u64,
    pub(crate) skipped_busy_buckets: usize,
    pub(crate) skipped_unowned_buckets: usize,
    pub(crate) errors: Vec<String>,
}

fn bucket_referenced_output_filename(bucket_dir: &Path) -> Result<Option<String>> {
    let receipt_path = bucket_dir.join("materialized-output-v1.json");
    let Some(receipt) = read_json::<OutputReceipt>(bucket_dir, &receipt_path)? else {
        return Ok(None);
    };
    if receipt.schema != CACHE_SCHEMA {
        return Ok(None);
    }
    let filename = format!("{}.json", receipt.revision);
    if !is_overlay_output_filename(&filename) {
        return Ok(None);
    }
    let target = bucket_dir.join(&filename);
    validate_cache_path(bucket_dir, &target)?;
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => Ok(Some(filename)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn inspect_overlay_cache_at(
    home: &Path,
    mut entry_budget: Option<usize>,
) -> Result<OverlayCacheAudit> {
    let mut audit = OverlayCacheAudit::default();
    let overlay_root = home.join("overlay-index-v1");
    match fs::symlink_metadata(&overlay_root) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            bail!(
                "overlay-index-v1 must be a regular non-symlink directory: {}",
                overlay_root.display()
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(audit),
        Err(error) => return Err(error.into()),
    }

    for bucket_entry in super::read_dir_rebuilt_under_base(&overlay_root, &overlay_root)
        .with_context(|| format!("scan overlay buckets under {}", overlay_root.display()))?
    {
        if let Some(ref mut remaining) = entry_budget {
            if *remaining == 0 {
                audit.budget_exhausted = true;
                return Ok(audit);
            }
            *remaining -= 1;
        }
        let Ok(bucket_entry) = bucket_entry else {
            audit.skipped_buckets += 1;
            continue;
        };
        let bucket_dir = bucket_entry.path();
        let Ok(meta) = fs::symlink_metadata(&bucket_dir) else {
            audit.skipped_buckets += 1;
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        audit.buckets_scanned += 1;
        let Ok(keep_name) = bucket_referenced_output_filename(&bucket_dir) else {
            audit.skipped_buckets += 1;
            continue;
        };
        let Ok(entries) = super::read_dir_rebuilt_under_base(&overlay_root, &bucket_dir) else {
            audit.skipped_buckets += 1;
            continue;
        };
        let mut bucket_stale = 0usize;
        for entry in entries {
            if let Some(ref mut remaining) = entry_budget {
                if *remaining == 0 {
                    audit.budget_exhausted = true;
                    if bucket_stale > 0 {
                        audit.stale_buckets += 1;
                    }
                    return Ok(audit);
                }
                *remaining -= 1;
            }
            let Ok(entry) = entry else {
                continue;
            };
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_overlay_output_filename(&name) || keep_name.as_deref() == Some(name.as_str()) {
                continue;
            }
            let path = entry.path();
            if let Ok(file_meta) = fs::symlink_metadata(&path)
                && file_meta.is_file()
                && !file_meta.file_type().is_symlink()
            {
                bucket_stale += 1;
                audit.stale_files += 1;
                audit.stale_bytes = audit.stale_bytes.saturating_add(file_meta.len());
            }
        }
        if bucket_stale > 0 {
            audit.stale_buckets += 1;
        }
    }
    Ok(audit)
}

fn find_bucket_producer_lock(bucket_dir: &Path) -> Option<PathBuf> {
    let entries = super::read_dir_rebuilt_under_base(bucket_dir, bucket_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("producer-") && name.ends_with(".lock") {
            let path = entry.path();
            if validate_cache_path(bucket_dir, &path).is_ok() {
                return Some(path);
            }
        }
    }
    None
}

pub(crate) fn prune_overlay_cache_at(
    home: &Path,
    dry_run: bool,
) -> Result<OverlayCachePruneReport> {
    let mut report = OverlayCachePruneReport::default();
    let overlay_root = home.join("overlay-index-v1");
    match fs::symlink_metadata(&overlay_root) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            bail!(
                "overlay-index-v1 must be a regular non-symlink directory: {}",
                overlay_root.display()
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(error) => return Err(error.into()),
    }
    let canonical_home = home
        .canonicalize()
        .with_context(|| format!("canonicalize AICX home {}", home.display()))?;
    let expected_home_digest = digest(&(
        CACHE_OWNER_SCHEMA,
        canonical_home.to_string_lossy().as_ref(),
    ))?;

    for bucket_entry in super::read_dir_rebuilt_under_base(&overlay_root, &overlay_root)
        .with_context(|| format!("scan overlay buckets under {}", overlay_root.display()))?
    {
        let bucket_entry = match bucket_entry {
            Ok(entry) => entry,
            Err(error) => {
                report.errors.push(format!("read bucket entry: {error}"));
                continue;
            }
        };
        let bucket_dir = bucket_entry.path();
        let Ok(meta) = fs::symlink_metadata(&bucket_dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }

        let owner_path = bucket_dir.join("catalog-cache-owner-v1.json");
        let owner = match read_json_strict::<CacheOwner>(&bucket_dir, &owner_path, "cache-owner") {
            Ok(Some(owner)) => {
                if owner.schema != CACHE_OWNER_SCHEMA
                    || owner.canonical_home_digest != expected_home_digest
                {
                    report.skipped_unowned_buckets += 1;
                    report.errors.push(format!(
                        "owner mismatch under {}; skipping",
                        bucket_dir.display()
                    ));
                    continue;
                }
                Some(owner)
            }
            Ok(None) => {
                if directory_has_source_slot_name(&bucket_dir).unwrap_or(true) {
                    report.skipped_unowned_buckets += 1;
                    continue;
                }
                None
            }
            Err(error) => {
                report.skipped_unowned_buckets += 1;
                report.errors.push(format!(
                    "unreadable owner marker under {}: {error}",
                    bucket_dir.display()
                ));
                continue;
            }
        };

        let _producer_lock = if !dry_run {
            let lock_path = owner
                .as_ref()
                .map(|o| {
                    bucket_dir.join(format!("producer-{}.lock", super::short_hash(&o.repo_id)))
                })
                .or_else(|| find_bucket_producer_lock(&bucket_dir));
            if let Some(lock_path) = lock_path {
                if validate_cache_path(&bucket_dir, &lock_path).is_err() {
                    report.skipped_unowned_buckets += 1;
                    continue;
                }
                match crate::locks::acquire_exclusive_with_timeout(
                    &lock_path,
                    std::time::Duration::ZERO,
                ) {
                    Ok(guard) => Some(guard),
                    Err(_) => {
                        report.skipped_busy_buckets += 1;
                        continue;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let keep_name = match bucket_referenced_output_filename(&bucket_dir) {
            Ok(keep) => keep,
            Err(error) => {
                report.errors.push(format!(
                    "invalid output receipt under {}: {error}",
                    bucket_dir.display()
                ));
                continue;
            }
        };

        let entries = match super::read_dir_rebuilt_under_base(&overlay_root, &bucket_dir) {
            Ok(entries) => entries,
            Err(error) => {
                report.errors.push(format!(
                    "scan overlay bucket {}: {error}",
                    bucket_dir.display()
                ));
                continue;
            }
        };

        let mut removed_in_bucket = 0usize;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    report.errors.push(format!("read bucket entry: {error}"));
                    continue;
                }
            };
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_overlay_output_filename(&name) || keep_name.as_deref() == Some(name.as_str()) {
                continue;
            }
            let path = entry.path();
            match fs::symlink_metadata(&path) {
                Ok(file_meta) if file_meta.is_file() && !file_meta.file_type().is_symlink() => {
                    let bytes = file_meta.len();
                    if dry_run {
                        removed_in_bucket += 1;
                        report.removed_files += 1;
                        report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
                    } else {
                        match fs::remove_file(&path) {
                            Ok(()) => {
                                removed_in_bucket += 1;
                                report.removed_files += 1;
                                report.reclaimed_bytes =
                                    report.reclaimed_bytes.saturating_add(bytes);
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(error) => {
                                report.errors.push(format!("{}: {error}", path.display()))
                            }
                        }
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => report.errors.push(format!("{}: {error}", path.display())),
            }
        }
        if removed_in_bucket > 0 {
            report.buckets_cleaned += 1;
        }
    }
    Ok(report)
}

pub(super) fn is_overlay_output_filename(name: &str) -> bool {
    name.strip_prefix("ov1:")
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|rev| {
            !rev.is_empty()
                && !rev.contains('/')
                && !rev.contains('\\')
                && !rev.contains('\0')
                && rev != "."
                && rev != ".."
        })
}

fn source_slot_name(row: &SourceRow) -> Result<String> {
    Ok(format!(
        "catalog-source-v1-{}.json",
        digest(&(
            &row.entry.agent,
            &row.entry.session_id,
            &row.entry.source_path
        ))?
    ))
}

fn is_source_slot_name(name: &str) -> bool {
    let Some(digest) = name
        .strip_prefix("catalog-source-v1-")
        .and_then(|name| name.strip_suffix(".json"))
    else {
        return false;
    };
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn report_skip(entry: &CatalogEntry, reason: &str) {
    let message = format!(
        "intents_source_skip source_ref={} error={}",
        diagnostic_source_ref(entry),
        if reason.contains("missing") {
            "source file is missing"
        } else if reason.contains("partial parser coverage") {
            "partial parser coverage; current claims are not cached"
        } else {
            "source unavailable or invalid; current claims are not cached"
        }
    );
    crate::diagnostics::log_describe(&message);
    eprintln!("overlay: {message}");
}

fn diagnostic_source_ref(entry: &CatalogEntry) -> String {
    let mut hasher = Sha256::new();
    hasher.update(entry.agent.as_bytes());
    hasher.update(b"\0");
    hasher.update(entry.session_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(entry.source_path.as_bytes());
    hex::encode(hasher.finalize())[..16].to_owned()
}

fn digest(value: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

/// New cache files are flat children of a canonical, user-selected index root.
/// Refuse symlinks (even in-root) rather than following attacker-selected data.
pub(super) fn validate_cache_path(root: &Path, path: &Path) -> Result<()> {
    let canonical_root = root.canonicalize()?;
    if path
        .parent()
        .context("cache has no parent")?
        .canonicalize()?
        != canonical_root
    {
        bail!("overlay cache path escapes index root: {}", path.display());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
            bail!(
                "overlay cache path must be a regular non-symlink file: {}",
                path.display()
            );
        }
        Ok(_) => {
            super::rebuild_under_root(&canonical_root, path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn read_cache_bytes(root: &Path, path: &Path) -> Result<Option<Vec<u8>>> {
    validate_cache_path(root, path)?;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("read overlay cache {}", path.display()));
        }
    };
    validate_cache_path(root, path)?;
    let mut bytes = Vec::new();
    use std::io::Read;
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

pub(super) fn read_json<T: DeserializeOwned>(root: &Path, path: &Path) -> Result<Option<T>> {
    // Invalid disposable derived JSON is a cache miss, never stale output.
    Ok(read_cache_bytes(root, path)?.and_then(|bytes| serde_json::from_slice(&bytes).ok()))
}

pub(super) fn read_json_strict<T: DeserializeOwned>(
    root: &Path,
    path: &Path,
    registry: &'static str,
) -> Result<Option<T>> {
    let path_ref = diagnostic_path_ref(path);
    let Some(bytes) = read_cache_bytes(root, path).map_err(|_| {
        anyhow::anyhow!("read protected overlay registry {registry} path_ref={path_ref} failed")
    })?
    else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .with_context(|| format!("parse protected overlay registry {registry} path_ref={path_ref}"))
        .map(Some)
}

fn diagnostic_path_ref(path: &Path) -> String {
    hex::encode(Sha256::digest(path.to_string_lossy().as_bytes()))[..16].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intents::{IntentsConfig, extract_intents_from_root_at_with_stats};
    use crate::timeline::FrameKind;

    type SourceReadHook = Box<dyn FnMut(&CatalogEntry)>;

    type IdentityCheckHook = Box<dyn FnMut(&Path)>;

    thread_local! {
        /// Runs between a source read and its re-stat, so a test can play a
        /// writer that appends while overlay is reading.
        static AFTER_SOURCE_READ: std::cell::RefCell<Option<SourceReadHook>> =
            const { std::cell::RefCell::new(None) };
        /// Runs between the two identity samples inside `ready_source`.
        static DURING_IDENTITY_CHECK: std::cell::RefCell<Option<IdentityCheckHook>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_source_read(entry: &CatalogEntry) {
        AFTER_SOURCE_READ.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(entry);
            }
        });
    }

    fn while_reading(hook: impl FnMut(&CatalogEntry) + 'static) {
        AFTER_SOURCE_READ.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn during_identity_check(path: &Path) {
        DURING_IDENTITY_CHECK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(path);
            }
        });
    }

    fn while_checking_identity(hook: impl FnMut(&Path) + 'static) {
        DURING_IDENTITY_CHECK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    fn writer_settles() {
        AFTER_SOURCE_READ.with(|slot| *slot.borrow_mut() = None);
        DURING_IDENTITY_CHECK.with(|slot| *slot.borrow_mut() = None);
    }

    fn append_line(path: &str) {
        use std::io::Write;
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "DECISION: a live writer appended while overlay read").unwrap();
    }

    fn append_while_reading(session: &'static str) {
        while_reading(move |entry| {
            if entry.session_id == session {
                append_line(&entry.source_path);
            }
        });
    }

    fn write_catalog_rows(home: &Path, rows: &[CatalogEntry]) {
        let path = crate::catalog::sessions_path_for(home);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = rows
            .iter()
            .map(|entry| serde_json::to_string(entry).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(path, text).unwrap();
    }

    #[test]
    fn busy_writer_serves_last_complete_read_and_keeps_the_feed_uncached() {
        let fixture = Fixture::new();
        let (warm, _) = fixture.load(false);
        assert!(warm.iter().any(|item| item.session_id == "session-0"));
        // The writer appended since the warm build, so session-0 is re-read,
        // and it keeps appending while that read is in flight.
        append_line(&fixture.rows[0].source_path);
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (busy, stats) = result.expect("one live writer must not fail the overlay");
        assert!(!stats.feed_cache_hit);
        assert!(
            busy.iter().any(|item| item.session_id == "session-0"),
            "the last complete read keeps session-0 claims visible"
        );
        assert!(busy.iter().any(|item| item.session_id == "session-1"));
        // Nothing from the busy build was cached: the next quiet build reads
        // session-0 fresh, and only the build after that hits the feed cache.
        let (_, quiet) = fixture.load(false);
        assert!(!quiet.feed_cache_hit);
        assert_eq!(quiet.source_sessions_parsed, 1);
        assert!(fixture.load(false).1.feed_cache_hit);
    }

    #[test]
    fn busy_writer_without_a_complete_read_is_skipped_not_fatal() {
        let fixture = Fixture::new();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("one live writer must not fail the overlay");
        assert!(!stats.feed_cache_hit);
        assert!(items.iter().all(|item| item.session_id != "session-0"));
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!fixture.root.join("catalog-feed-v1.json").exists());
    }

    #[test]
    fn writer_appending_after_a_clean_read_does_not_fail_the_build() {
        let fixture = Fixture::new();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        // session-0 is read cleanly first; its writer appends while session-1
        // is being read, i.e. after session-0's read was verified.
        let session_0 = fixture.rows[0].source_path.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                append_line(&session_0);
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, _) = result.expect("a later append must not fail a consistent build");
        assert!(items.iter().any(|item| item.session_id == "session-0"));
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        // The appended source no longer matches the cached key: the next build
        // re-reads only session-0.
        let (_, next) = fixture.load(false);
        assert!(!next.feed_cache_hit);
        assert_eq!(next.source_sessions_parsed, 1);
        assert_eq!(next.source_sessions_reused, 1);
    }

    #[test]
    fn busy_writer_does_not_excuse_other_changes_during_the_build() {
        let fixture = Fixture::new();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        let home = fixture.home.clone();
        let mut renamed = fixture.rows.clone();
        renamed[1].title = Some("renamed while overlay was building".to_owned());
        while_reading(move |entry| {
            if entry.session_id == "session-0" {
                append_line(&entry.source_path);
                write_catalog_rows(&home, &renamed);
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        assert!(result.is_err(), "a catalog change is not a busy writer");
    }

    #[test]
    fn source_removed_during_its_read_does_not_serve_cached_frames() {
        let fixture = Fixture::new();
        fixture.load(false);
        // The warm slot must miss, or the build never re-reads and the removal
        // happens after publication.
        append_line(&fixture.rows[0].source_path);
        let path = fixture.rows[0].source_path.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-0" {
                fs::remove_file(&path).unwrap();
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let error = result.expect_err("a source that disappears is not a live append");
        let message = format!("{error:#}");
        assert!(
            message.contains("no longer readable"),
            "cached frames must not stand in for a source that failed its access check: {message}"
        );
    }

    #[test]
    fn busy_fallback_does_not_republish_frames_from_an_older_ignore_policy() {
        let fixture = Fixture::new();
        fixture.load(false);
        fs::write(fixture.home.join(".aicxignore"), "/repo/aicx-0\n").unwrap();
        append_line(&fixture.rows[0].source_path);
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("one busy source must not fail the overlay");
        assert!(
            items.iter().all(|item| item.session_id != "session-0"),
            "frames cached under the previous ignore policy must not be republished"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!stats.feed_cache_hit);
    }

    #[test]
    fn busy_fallback_rejects_a_slot_that_has_no_policy_provenance() {
        let fixture = Fixture::new();
        fixture.load(false);
        rewrite_slot_without_provenance(&fixture, &fixture.rows[0]);
        append_line(&fixture.rows[0].source_path);
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("a slot without provenance is skipped, not fatal");
        assert!(
            items.iter().all(|item| item.session_id != "session-0"),
            "a pre-provenance slot does not prove which policy produced its frames"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!stats.feed_cache_hit);
    }

    #[test]
    fn exact_source_hit_still_accepts_a_slot_written_before_provenance() {
        let fixture = Fixture::new();
        fixture.load(false);
        fs::remove_file(fixture.root.join("catalog-feed-v1.json")).unwrap();
        rewrite_slot_without_provenance(&fixture, &fixture.rows[0]);
        let (items, stats) = fixture.load(false);
        assert_eq!(stats.source_sessions_parsed, 0);
        assert_eq!(stats.source_sessions_reused, 2);
        assert!(items.iter().any(|item| item.session_id == "session-0"));
    }

    #[test]
    fn reused_source_that_disappears_before_publish_is_not_served() {
        let fixture = Fixture::new();
        fixture.load(false);
        // session-1 must be parsed so the build stays open after session-0's
        // slot was reused with no per-read re-stat.
        append_line(&fixture.rows[1].source_path);
        let session_0 = fixture.rows[0].source_path.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                fs::remove_file(&session_0).unwrap();
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let error = result.expect_err("a reused slot is not published after its source disappears");
        let message = format!("{error:#}");
        assert!(
            message.contains("became unreadable or changed resolved path"),
            "{message}"
        );
    }

    fn rewrite_slot_without_provenance(fixture: &Fixture, row: &CatalogEntry) {
        let slot = digest(&(&row.agent, &row.session_id, &row.source_path)).unwrap();
        let path = fixture.root.join(format!("catalog-source-v1-{slot}.json"));
        let mut saved: ConversationCache = read_json(&fixture.root, &path).unwrap().unwrap();
        saved.checksum = conversation_cache_checksum(
            &saved.frames,
            &saved.scope,
            &saved.coverage,
            &saved.scope_receipt,
            None,
            None,
        )
        .unwrap();
        saved.provenance = None;
        saved.source_generation = None;
        atomic_write_json(&path, &saved).unwrap();
    }

    fn truncate_in_place(path: &str) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(0).unwrap();
    }

    fn replace_at_same_path(path: &str) {
        fs::remove_file(path).unwrap();
        // Shorter than the fixture source, so a recycled inode still fails
        // the length check. The identity check is locked by the unit test
        // that grows the file and changes its device or inode word.
        fs::write(path, "DECISION: replaced in src/x.rs\n").unwrap();
    }

    #[test]
    fn truncation_during_read_is_not_a_live_append() {
        let fixture = Fixture::new();
        fixture.load(false);
        append_line(&fixture.rows[0].source_path);
        let path = fixture.rows[0].source_path.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-0" {
                truncate_in_place(&path);
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("truncation during a read is not an append")
        );
        assert!(message.contains("truncated or replaced"), "{message}");
    }

    #[test]
    fn same_path_replacement_during_read_is_not_a_live_append() {
        let fixture = Fixture::new();
        fixture.load(false);
        append_line(&fixture.rows[0].source_path);
        let path = fixture.rows[0].source_path.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-0" {
                replace_at_same_path(&path);
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("replacing a source during its read is not an append")
        );
        assert!(message.contains("truncated or replaced"), "{message}");
    }

    #[test]
    fn truncation_after_a_clean_read_is_not_published() {
        let fixture = Fixture::new();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        let session_0 = fixture.rows[0].source_path.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                truncate_in_place(&session_0);
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("a source truncated after its read must not be published")
        );
        assert!(
            message.contains("truncated or replaced during build"),
            "{message}"
        );
    }

    #[test]
    fn same_path_replacement_after_a_clean_read_is_not_published() {
        let fixture = Fixture::new();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        let session_0 = fixture.rows[0].source_path.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                replace_at_same_path(&session_0);
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("a source replaced after its read must not be published")
        );
        assert!(
            message.contains("truncated or replaced during build"),
            "{message}"
        );
    }

    #[test]
    fn truncated_source_does_not_reuse_its_longer_slot() {
        let fixture = Fixture::new();
        let (warm, _) = fixture.load(false);
        assert!(warm.iter().any(|item| item.session_id == "session-0"));
        truncate_in_place(&fixture.rows[0].source_path);
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("a stale longer slot is skipped, not fatal");
        assert!(
            items.iter().all(|item| item.session_id != "session-0"),
            "frames from before the truncation must not be republished"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!stats.feed_cache_hit);
    }

    #[test]
    fn replaced_source_does_not_reuse_its_previous_generation() {
        let fixture = Fixture::new();
        let (warm, _) = fixture.load(false);
        assert!(warm.iter().any(|item| item.session_id == "session-0"));
        replace_at_same_path(&fixture.rows[0].source_path);
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("a previous generation is skipped, not fatal");
        assert!(
            items.iter().all(|item| item.session_id != "session-0"),
            "frames from the replaced file must not be republished"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!stats.feed_cache_hit);
    }

    fn retarget_session_0_to_copilot(fixture: &mut Fixture) -> (PathBuf, PathBuf) {
        let session = fixture
            .home
            .join(".copilot/session-state/00000000-0000-0000-0000-000000000042");
        fs::create_dir_all(&session).unwrap();
        let source = session.join("events.jsonl");
        fs::write(
            &source,
            "DECISION: preserve source 0 in src/source-0.rs\nWHY: keep every original evidence reference.\n",
        )
        .unwrap();
        let workspace = session.join("workspace.yaml");
        fs::write(&workspace, "cwd: /repo/aicx-0\nrepository: Loctree/aicx\n").unwrap();
        fixture.rows[0].source_path = source.to_string_lossy().into_owned();
        fixture.write_catalog();
        (source, workspace)
    }

    fn retarget_session_0_to_agy(fixture: &mut Fixture) -> (PathBuf, PathBuf) {
        let dir = fixture.home.join(".gemini/antigravity-cli/conversations");
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("11111111-1111-4111-8111-111111111111.db");
        fs::write(
            &source,
            "DECISION: preserve source 0 in src/source-0.rs\nWHY: keep every original evidence reference.\n",
        )
        .unwrap();
        let wal = source.with_extension("db-wal");
        fs::write(&wal, b"wal-frame-0").unwrap();
        fixture.rows[0].source_path = source.to_string_lossy().into_owned();
        fixture.write_catalog();
        (source, wal)
    }

    fn grow_wal(path: &Path) {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        file.write_all(b"wal-update-or-delete").unwrap();
    }

    #[test]
    fn copilot_event_append_with_a_stable_workspace_still_serves_last_read() {
        let mut fixture = Fixture::new();
        let (source, _) = retarget_session_0_to_copilot(&mut fixture);
        let (warm, _) = fixture.load(false);
        assert!(warm.iter().any(|item| item.session_id == "session-0"));
        append_line(&source.to_string_lossy());
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (busy, _) =
            result.expect("an event append must not fail when workspace.yaml is stable");
        assert!(
            busy.iter().any(|item| item.session_id == "session-0"),
            "a stable workspace still allows the last complete read"
        );
    }

    #[test]
    fn workspace_edit_after_a_clean_read_is_not_published() {
        let mut fixture = Fixture::new();
        let (_, workspace) = retarget_session_0_to_copilot(&mut fixture);
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                fs::write(&workspace, "cwd: /repo/other\nrepository: Other/repo\n").unwrap();
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("a workspace.yaml edit after a clean read must not be published")
        );
        assert!(
            message.contains("sidecar changed during build"),
            "{message}"
        );
    }

    #[test]
    fn workspace_removal_after_a_clean_read_is_not_published() {
        let mut fixture = Fixture::new();
        let (_, workspace) = retarget_session_0_to_copilot(&mut fixture);
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                fs::remove_file(&workspace).unwrap();
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("removing workspace.yaml after a clean read must not be published")
        );
        assert!(
            message.contains("sidecar changed during build"),
            "{message}"
        );
    }

    #[test]
    fn workspace_edit_does_not_reuse_its_previous_generation() {
        let mut fixture = Fixture::new();
        let (source, workspace) = retarget_session_0_to_copilot(&mut fixture);
        let (warm, _) = fixture.load(false);
        assert!(warm.iter().any(|item| item.session_id == "session-0"));
        fs::write(&workspace, "cwd: /repo/other\nrepository: Other/repo\n").unwrap();
        append_line(&source.to_string_lossy());
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("a stale workspace slot is skipped, not fatal");
        assert!(
            items.iter().all(|item| item.session_id != "session-0"),
            "frames attributed to the previous workspace.yaml must not be republished"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!stats.feed_cache_hit);
    }

    #[test]
    fn workspace_removal_does_not_reuse_its_previous_generation() {
        let mut fixture = Fixture::new();
        let (source, workspace) = retarget_session_0_to_copilot(&mut fixture);
        let (warm, _) = fixture.load(false);
        assert!(warm.iter().any(|item| item.session_id == "session-0"));
        fs::remove_file(&workspace).unwrap();
        append_line(&source.to_string_lossy());
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("a removed workspace slot is skipped, not fatal");
        assert!(
            items.iter().all(|item| item.session_id != "session-0"),
            "frames attributed to a removed workspace.yaml must not be republished"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!stats.feed_cache_hit);
    }

    #[test]
    fn wal_growth_after_a_clean_read_is_not_published() {
        let mut fixture = Fixture::new();
        let (_, wal) = retarget_session_0_to_agy(&mut fixture);
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                grow_wal(&wal);
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("a .db-wal change after a clean read must not be published")
        );
        assert!(
            message.contains("sidecar changed during build"),
            "{message}"
        );
    }

    #[test]
    fn wal_growth_does_not_reuse_its_previous_generation() {
        let mut fixture = Fixture::new();
        let (source, wal) = retarget_session_0_to_agy(&mut fixture);
        let (warm, _) = fixture.load(false);
        assert!(warm.iter().any(|item| item.session_id == "session-0"));
        grow_wal(&wal);
        append_line(&source.to_string_lossy());
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("a stale wal slot is skipped, not fatal");
        assert!(
            items.iter().all(|item| item.session_id != "session-0"),
            "frames from before a .db-wal update must not be republished"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!stats.feed_cache_hit);
    }

    #[test]
    fn wal_removal_after_a_clean_read_is_not_published() {
        let mut fixture = Fixture::new();
        let (_, wal) = retarget_session_0_to_agy(&mut fixture);
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                fs::remove_file(&wal).unwrap();
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("removing .db-wal after a clean read must not be published")
        );
        assert!(
            message.contains("sidecar changed during build"),
            "{message}"
        );
    }

    fn arm_after_session_1(flag: &std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let flag = flag.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
    }

    #[test]
    fn append_during_closing_identity_check_is_a_live_writer() {
        let fixture = Fixture::new();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        let session_0 = PathBuf::from(&fixture.rows[0].source_path)
            .canonicalize()
            .unwrap();
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        arm_after_session_1(&armed);
        let target = session_0.clone();
        while_checking_identity(move |checked| {
            if armed.load(std::sync::atomic::Ordering::SeqCst) && checked == target {
                armed.store(false, std::sync::atomic::Ordering::SeqCst);
                append_line(&target.to_string_lossy());
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, _) = result.expect("an append during the closing re-stat is a live writer");
        assert!(items.iter().any(|item| item.session_id == "session-0"));
        assert!(items.iter().any(|item| item.session_id == "session-1"));
    }

    #[test]
    fn removal_during_closing_identity_check_is_still_lost() {
        let fixture = Fixture::new();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        let session_0 = PathBuf::from(&fixture.rows[0].source_path)
            .canonicalize()
            .unwrap();
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        arm_after_session_1(&armed);
        let target = session_0.clone();
        while_checking_identity(move |checked| {
            if armed.load(std::sync::atomic::Ordering::SeqCst) && checked == target {
                armed.store(false, std::sync::atomic::Ordering::SeqCst);
                fs::remove_file(&target).unwrap();
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("a source removed during the closing re-stat is not an append")
        );
        assert!(
            message.contains("unreadable or changed resolved path"),
            "{message}"
        );
    }

    #[test]
    fn same_length_wal_header_rewrite_does_not_reuse_its_previous_generation() {
        let mut fixture = Fixture::new();
        let (source, wal) = retarget_session_0_to_agy(&mut fixture);
        let (warm, _) = fixture.load(false);
        assert!(warm.iter().any(|item| item.session_id == "session-0"));
        let mut bytes = fs::read(&wal).unwrap();
        assert!(!bytes.is_empty());
        bytes[0] ^= 0xff;
        use std::io::Write;
        let mut file = fs::OpenOptions::new().write(true).open(&wal).unwrap();
        file.write_all(&bytes).unwrap();
        append_line(&source.to_string_lossy());
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("a rewritten wal header is skipped, not fatal");
        assert!(
            items.iter().all(|item| item.session_id != "session-0"),
            "frames from before a same-length wal rewrite must not be republished"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!stats.feed_cache_hit);
    }

    /// The WAL file is removed when the last connection closes, so the
    /// returned connection has to stay open until the evidence is read.
    fn open_restarted_agy_db(path: &Path) -> rusqlite::Connection {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT)", [])
            .unwrap();
        conn.execute("INSERT INTO t (body) VALUES (?1)", ["old claim"])
            .unwrap();
        conn.query_row("PRAGMA wal_checkpoint(RESTART)", [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .unwrap();
        conn
    }

    fn rewrite_wal_transaction(conn: &rusqlite::Connection) {
        rewrite_wal_body(conn, "new claim");
    }

    fn rewrite_wal_body(conn: &rusqlite::Connection, body: &str) {
        conn.execute("UPDATE t SET body = ?1 WHERE id = 1", [body])
            .unwrap();
    }

    fn agy_db(home: &Path) -> PathBuf {
        home.join(".gemini/antigravity-cli/conversations/11111111-1111-4111-8111-111111111111.db")
    }

    #[test]
    fn wal_checkpoint_restart_rewrites_the_header_at_the_same_length() {
        let fixture = Fixture::new();
        let db = agy_db(&fixture.home);
        let conn = open_restarted_agy_db(&db);
        let allow = source_allowlist(&fixture.home);
        let before = ready_source(&allow, &db).unwrap();
        rewrite_wal_transaction(&conn);
        let after = ready_source(&allow, &db).unwrap();
        let was = before.1.wal_sidecar.clone().unwrap();
        let now = after.1.wal_sidecar.clone().unwrap();
        assert!(was.present && now.present);
        assert_eq!(was.len, now.len, "restart reuse keeps the wal length");
        assert_eq!(
            was.identity, now.identity,
            "restart reuse keeps the wal inode"
        );
        assert_ne!(was.header, now.header);
        assert_eq!(before.1.len, after.1.len);
        assert_eq!(source_identity(&before.1), source_identity(&after.1));
        assert!(!fingerprint_continues(&before.1, &after.1));
        assert!(!SourceGeneration::capture(&before.1).continues_into(&after.1));
    }

    #[test]
    fn wal_checkpoint_rewrite_after_a_clean_read_is_not_published() {
        let mut fixture = Fixture::new();
        let db = agy_db(&fixture.home);
        let conn = std::sync::Arc::new(std::sync::Mutex::new(open_restarted_agy_db(&db)));
        fixture.rows[0].source_path = db.to_string_lossy().into_owned();
        fixture.write_catalog();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        let during_build = conn.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                rewrite_wal_transaction(&during_build.lock().expect("wal connection"));
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        drop(conn);
        let message = format!(
            "{:#}",
            result.expect_err("a wal checkpoint rewrite after a clean read must not be published")
        );
        assert!(
            message.contains("sidecar changed during build"),
            "{message}"
        );
    }

    #[test]
    fn second_commit_after_restart_keeps_the_header_and_changes_frames() {
        let fixture = Fixture::new();
        let db = agy_db(&fixture.home);
        let conn = open_restarted_agy_db(&db);
        rewrite_wal_body(&conn, "new claim");
        let allow = source_allowlist(&fixture.home);
        let before = ready_source(&allow, &db).unwrap();
        rewrite_wal_body(&conn, "newer claim");
        let after = ready_source(&allow, &db).unwrap();
        let was = before.1.wal_sidecar.clone().unwrap();
        let now = after.1.wal_sidecar.clone().unwrap();
        assert!(was.present && now.present);
        assert_eq!(was.len, now.len, "the retained allocation keeps its length");
        assert_eq!(
            was.identity, now.identity,
            "the retained allocation keeps its inode"
        );
        assert_eq!(
            was.header, now.header,
            "the 32-byte header stays put on the second commit"
        );
        assert_ne!(
            was.frames, now.frames,
            "frame headers record the page rewrite"
        );
        assert_eq!(before.1.len, after.1.len);
        assert_eq!(source_identity(&before.1), source_identity(&after.1));
        assert!(!fingerprint_continues(&before.1, &after.1));
        assert!(!SourceGeneration::capture(&before.1).continues_into(&after.1));
    }

    #[test]
    fn second_wal_commit_after_a_clean_read_is_not_published() {
        let mut fixture = Fixture::new();
        let db = agy_db(&fixture.home);
        let conn = std::sync::Arc::new(std::sync::Mutex::new(open_restarted_agy_db(&db)));
        rewrite_wal_body(&conn.lock().expect("wal connection"), "new claim");
        fixture.rows[0].source_path = db.to_string_lossy().into_owned();
        fixture.write_catalog();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        let during_build = conn.clone();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                rewrite_wal_body(&during_build.lock().expect("wal connection"), "newer claim");
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        drop(conn);
        let message = format!(
            "{:#}",
            result.expect_err("a second wal commit after a clean read must not be published")
        );
        assert!(
            message.contains("sidecar changed during build")
                || message.contains("truncated or replaced during build"),
            "{message}"
        );
    }

    #[test]
    fn same_length_inplace_edit_after_a_clean_read_is_not_published() {
        let fixture = Fixture::new();
        let source = fixture.rows[0].source_path.clone();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        while_reading(move |entry| {
            if entry.session_id == "session-1" {
                rewrite_same_length(&source);
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err("a same-length edit after a clean read must not be published")
        );
        assert!(
            message.contains("truncated or replaced during build"),
            "{message}"
        );
    }

    #[test]
    fn same_length_inplace_edit_is_not_a_live_append() {
        let fixture = Fixture::new();
        fixture.load(false);
        let source = fixture.rows[0].source_path.clone();
        // The opening snapshot has to miss the warm key, or the build never
        // re-reads and the during-read edit does not run. The edit itself
        // then keeps that longer length and moves mtime and ctime.
        append_line(&source);
        while_reading(move |entry| {
            if entry.session_id == "session-0" {
                rewrite_same_length(&source);
            }
        });
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let message = format!(
            "{:#}",
            result.expect_err(
                "a same-length edit during the read must not fall back to stale frames"
            )
        );
        assert!(message.contains("truncated or replaced"), "{message}");
    }

    fn rewrite_same_length(path: &str) {
        use std::io::Write;
        // A same-length write in the same timestamp tick does not move mtime
        // or ctime. Step past that tick so the edit is visible to the check.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let bytes = fs::read(path).unwrap();
        let mut edited = bytes;
        let pos = edited.iter().position(|byte| *byte == b'D').unwrap();
        edited[pos] = b'X';
        let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all(&edited).unwrap();
    }

    fn retarget_session_0_to_codex(fixture: &mut Fixture, closed: bool) -> (PathBuf, PathBuf) {
        let fleet = fixture.home.join("fleet-checkout");
        fs::create_dir_all(fleet.join(".git")).unwrap();
        let fleet = fs::canonicalize(&fleet).unwrap();
        fs::write(
            fixture.home.join(".aicxignore"),
            format!("{}\n", fleet.display()),
        )
        .unwrap();
        let source = fixture.home.join("session-0.jsonl");
        let mut body = String::from(
            r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s0","cwd":"/sessions/vista"}}
{"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":"/sessions/vista"}}
{"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"DECISION: preserve the vista claim in src/vista.rs\nWHY: keep every original evidence reference."}]}}
"#,
        );
        if closed {
            body.push_str(
                "{\"timestamp\":\"2026-01-01T00:01:20Z\",\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/sessions/vista\"}}\n",
            );
        }
        fs::write(&source, body).unwrap();
        fixture.rows[0].agent = "codex".to_owned();
        fixture.rows[0].cwd = Some("/sessions/vista".to_owned());
        fixture.rows[0].source_path = source.to_string_lossy().into_owned();
        fixture.write_catalog();
        (source, fleet)
    }

    fn append_fleet_tool_call(source: &Path, fleet: &Path) {
        use std::io::Write;
        let input = format!(
            "const r = await tools.exec_command({{cmd:\"npm test\",\"workdir\":\"{}\"}});",
            fleet.display()
        );
        let line = serde_json::json!({
            "timestamp": "2026-01-01T00:02:10Z",
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call",
                "name": "exec",
                "call_id": "c1",
                "input": input,
            }
        });
        let mut file = fs::OpenOptions::new().append(true).open(source).unwrap();
        writeln!(file, "{line}").unwrap();
    }

    #[test]
    fn open_codex_window_append_does_not_republish_an_ignored_workdir() {
        let mut fixture = Fixture::new();
        let (source, fleet) = retarget_session_0_to_codex(&mut fixture, false);
        let (warm, _) = fixture.load(false);
        assert!(
            warm.iter().any(|item| item.session_id == "session-0"),
            "the open window is visible before the ignored workdir arrives"
        );
        append_fleet_tool_call(&source, &fleet);
        let (_, frames, _, _, receipt) =
            crate::source_index::read_catalog_conversation_checked_with_scope_receipt_at(
                &fixture.home,
                &fixture.rows[0],
            )
            .expect("fresh parse of the appended tool call");
        assert!(
            frames
                .iter()
                .all(|frame| !frame.message.contains("vista claim")),
            "a fresh parse drops the window once its workdir is ignored: {frames:?}"
        );
        assert_eq!(receipt.scope_windows_closed, Some(false));
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, stats) = result.expect("an open window is skipped, not fatal");
        assert!(
            items.iter().all(|item| item.session_id != "session-0"),
            "frames from before the ignored workdir must not be republished"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
        assert!(!stats.feed_cache_hit);
    }

    #[test]
    fn closed_codex_window_still_serves_its_last_complete_read() {
        let mut fixture = Fixture::new();
        let (source, fleet) = retarget_session_0_to_codex(&mut fixture, true);
        let (warm, _) = fixture.load(false);
        assert!(
            warm.iter().any(|item| item.session_id == "session-0"),
            "a closed window is cacheable"
        );
        append_fleet_tool_call(&source, &fleet);
        append_while_reading("session-0");
        let result = load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false);
        writer_settles();
        let (items, _) = result.expect("a closed window may fall back while a writer appends");
        assert!(
            items.iter().any(|item| item.session_id == "session-0"),
            "a later tool call does not rescope a window the parser already closed"
        );
        assert!(items.iter().any(|item| item.session_id == "session-1"));
    }

    struct Fixture {
        temp_root: PathBuf,
        home: PathBuf,
        root: PathBuf,
        rows: Vec<CatalogEntry>,
    }

    impl Fixture {
        fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let temp_root = std::env::temp_dir().join(format!(
                "aicx-overlay-cache-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            let home = temp_root.join("home");
            let root = home.join("overlay-index-v1/test");
            fs::create_dir_all(&root).unwrap();
            let mut rows = Vec::new();
            for n in 0..2 {
                let source = home.join(format!("source-{n}.log"));
                fs::write(&source, format!("DECISION: preserve source {n} in src/source-{n}.rs\nWHY: keep every original evidence reference.\n")).unwrap();
                rows.push(CatalogEntry {
                    schema: crate::catalog::CATALOG_SCHEMA.to_owned(),
                    session_id: format!("session-{n}"),
                    agent: "vibecrafted".to_owned(),
                    project: Some("Loctree/aicx".to_owned()),
                    date: Some("2026-09-03".to_owned()),
                    cwd: Some(format!("/repo/aicx-{n}")),
                    source_path: source.to_string_lossy().into_owned(),
                    source_len: None,
                    source_mtime_ns: None,
                    source_bundle_fingerprint: None,
                    title: None,
                    machine: None,
                    logical_session_id: None,
                    session_kind: None,
                });
            }
            let fixture = Self {
                temp_root,
                home,
                root,
                rows,
            };
            fixture.write_catalog();
            fixture
        }

        fn write_catalog(&self) {
            write_catalog_rows(&self.home, &self.rows);
        }

        fn load(&self, rebuild: bool) -> (Vec<OverlayFeedItem>, OverlayBuildStats) {
            claim_cache_owner(&self.root, &self.home, "Loctree/aicx").unwrap();
            load_catalog_feed(&self.home, "Loctree/aicx", &self.root, rebuild).unwrap()
        }

        fn source_slot(&self, row: &CatalogEntry) -> PathBuf {
            self.root.join(
                source_slot_name(&SourceRow {
                    entry: row.clone(),
                    state: SourceState::Missing,
                })
                .unwrap(),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.temp_root);
        }
    }

    fn absorbed_nested_workdir_fixture() -> (Fixture, PathBuf) {
        let mut fixture = Fixture::new();
        // One component per join: `a/b` keeps a `/` inside a Windows path, and
        // the recorded workdir is normalised to one separator.
        let parent = fixture.home.join("workspace").join("aicx");
        let nested = parent.join("vendor").join("fleet-bus");
        fs::create_dir_all(parent.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        let row = &mut fixture.rows[0];
        row.agent = "codex".to_owned();
        row.cwd = Some(parent.to_string_lossy().into_owned());
        let command = format!(
            "const r = await tools.exec_command({{cmd:\"ls\",workdir:{}}});",
            serde_json::to_string(&nested.to_string_lossy()).unwrap()
        );
        let records = [
            serde_json::json!({
                "timestamp": "2026-09-03T10:00:00Z", "type": "session_meta",
                "payload": {"id": row.session_id, "cwd": row.cwd}
            }),
            serde_json::json!({
                "timestamp": "2026-09-03T10:00:01Z", "type": "turn_context",
                "payload": {"cwd": row.cwd}
            }),
            serde_json::json!({
                "timestamp": "2026-09-03T10:00:02Z", "type": "response_item",
                "payload": {"type": "message", "role": "user", "content": [{
                    "type": "input_text",
                    "text": "DECISION: preserve the parent scope in src/layout-proof.rs. WHY: unchanged source bytes must not freeze checkout identity."
                }]}
            }),
            serde_json::json!({
                "timestamp": "2026-09-03T10:00:03Z", "type": "response_item",
                "payload": {"type": "custom_tool_call", "name": "exec",
                    "call_id": "layout-call", "input": command}
            }),
        ];
        fs::write(
            &row.source_path,
            records
                .iter()
                .map(|value| serde_json::to_string(value).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
        fixture.write_catalog();
        (fixture, nested)
    }

    #[test]
    fn reader_cache_invalidates_an_absorbed_workdir_layout_change() {
        let (fixture, nested) = absorbed_nested_workdir_fixture();
        let entry = &fixture.rows[0];
        let (cold, reused) = load_source_conversation(&fixture.home, entry).unwrap();
        assert!(!reused);
        assert!(!cold.2.scope_mixed());
        let root = fixture.home.join("reader-conversations-v1");
        let slot = root.join(
            source_slot_name(&SourceRow {
                entry: entry.clone(),
                state: SourceState::Missing,
            })
            .unwrap(),
        );
        let saved: ConversationCache = read_json(&root, &slot).unwrap().unwrap();
        let nested_path = nested.to_string_lossy().into_owned();
        // Windows CI is the only place this has failed; print what was
        // recorded so the next red run names the spelling, not just "false".
        assert!(
            saved.scope_receipt.recorded_workdirs.contains(&nested_path),
            "nested {nested_path:?} not in recorded {:?}",
            saved.scope_receipt.recorded_workdirs
        );
        assert!(
            !saved.scope.cwds.contains(&nested_path),
            "the fixture must require parser-owned raw paths, not reduced scope"
        );
        assert!(load_source_conversation(&fixture.home, entry).unwrap().1);

        fs::create_dir(nested.join(".git")).unwrap();
        let (changed, reused) = load_source_conversation(&fixture.home, entry).unwrap();
        assert!(!reused, "unchanged bytes cannot authorize stale scope");
        assert!(
            changed.2.scope_foreign_to(entry.cwd.as_deref()),
            "the new nested checkout must no longer inherit the parent scope"
        );
        assert_ne!(digest(&cold).unwrap(), digest(&changed).unwrap());
        assert!(load_source_conversation(&fixture.home, entry).unwrap().1);

        fs::remove_dir(nested.join(".git")).unwrap();
        let (restored, reused) = load_source_conversation(&fixture.home, entry).unwrap();
        assert!(!reused);
        assert_eq!(digest(&cold).unwrap(), digest(&restored).unwrap());
    }

    #[test]
    fn cache_only_source_read_never_fills_a_missing_or_changed_slot() {
        let (fixture, _) = absorbed_nested_workdir_fixture();
        let entry = &fixture.rows[0];
        let root = fixture.home.join("reader-conversations-v1");
        assert!(
            peek_source_conversation(&fixture.home, entry)
                .unwrap()
                .is_none()
        );
        assert!(!root.exists(), "a cold peek must not create a cache owner");
        let (cold, _) = load_source_conversation(&fixture.home, entry).unwrap();
        let slot = root.join(
            source_slot_name(&SourceRow {
                entry: entry.clone(),
                state: SourceState::Missing,
            })
            .unwrap(),
        );
        let bytes = fs::read(&slot).unwrap();
        let modified = fs::metadata(&slot).unwrap().modified().unwrap();
        let hit = peek_source_conversation(&fixture.home, entry)
            .unwrap()
            .expect("whole-session proof is already available");
        assert_eq!(digest(&hit).unwrap(), digest(&cold).unwrap());

        use std::io::Write;
        let mut source = fs::OpenOptions::new()
            .append(true)
            .open(&entry.source_path)
            .unwrap();
        writeln!(
            source,
            "{}",
            serde_json::json!({
                "timestamp": "2026-09-03T10:00:04Z",
                "type": "response_item",
                "payload": {"type": "message", "role": "user", "content": [{
                    "type": "input_text", "text": "DECISION: observe the new source turn."
                }]}
            })
        )
        .unwrap();
        assert!(
            peek_source_conversation(&fixture.home, entry)
                .unwrap()
                .is_none(),
            "a changed source has no current cached proof"
        );
        assert_eq!(fs::read(&slot).unwrap(), bytes);
        assert_eq!(fs::metadata(&slot).unwrap().modified().unwrap(), modified);
    }

    #[test]
    fn feed_cache_rechecks_raw_workdir_layout_before_a_hit() {
        let (fixture, nested) = absorbed_nested_workdir_fixture();
        let (cold, stats) = fixture.load(false);
        assert_eq!(stats.source_sessions_parsed, 2);
        assert!(
            cold.iter()
                .any(|item| item.theses.iter().any(|text| text.contains("parent scope")))
        );
        assert!(fixture.load(false).1.feed_cache_hit);

        fs::create_dir(nested.join(".git")).unwrap();
        let (changed, stats) = fixture.load(false);
        assert!(!stats.feed_cache_hit);
        assert_eq!(stats.source_sessions_parsed, 1);
        assert_eq!(stats.source_sessions_reused, 1);
        assert!(
            !changed
                .iter()
                .any(|item| item.theses.iter().any(|text| text.contains("parent scope")))
        );
        assert_ne!(digest(&cold).unwrap(), digest(&changed).unwrap());
        assert!(fixture.load(false).1.feed_cache_hit);
    }

    #[test]
    fn shared_source_fingerprint_tracks_copilot_workspace_changes() {
        let fixture = Fixture::new();
        let session = fixture
            .home
            .join(".copilot/session-state/00000000-0000-0000-0000-000000000042");
        fs::create_dir_all(&session).unwrap();
        let source = session.join("events.jsonl");
        let workspace = session.join("workspace.yaml");
        fs::write(&source, "{}\n").unwrap();
        fs::write(&workspace, "cwd: /repo/first\n").unwrap();
        let allow = source_allowlist(&fixture.home);
        let before = ready_source(&allow, &source).unwrap();
        assert!(before.1.bundle_fingerprint.is_some());
        fs::write(&workspace, "cwd: /repo/second\n").unwrap();
        let after = ready_source(&allow, &source).unwrap();
        assert_eq!(before.0, after.0);
        assert_eq!(before.1.len, after.1.len);
        assert_eq!(before.1.modified_ns, after.1.modified_ns);
        assert_ne!(before.1.bundle_fingerprint, after.1.bundle_fingerprint);
    }

    #[test]
    fn reader_source_cache_reuses_whole_scope_and_invalidates_appends() {
        let fixture = Fixture::new();
        let entry = &fixture.rows[0];
        let (cold, reused) = load_source_conversation(&fixture.home, entry).unwrap();
        assert!(!reused);
        let (warm, reused) = load_source_conversation(&fixture.home, entry).unwrap();
        assert!(reused);
        assert_eq!(digest(&cold).unwrap(), digest(&warm).unwrap());
        fs::write(
            &entry.source_path,
            "DECISION: preserve a newly appended source in src/new.rs\nWHY: current evidence must invalidate the warm cache.\n",
        )
        .unwrap();
        let (changed, reused) = load_source_conversation(&fixture.home, entry).unwrap();
        assert!(!reused);
        assert_ne!(digest(&cold).unwrap(), digest(&changed).unwrap());
    }

    #[test]
    fn reader_source_cache_does_not_serve_a_missing_source() {
        let fixture = Fixture::new();
        let entry = &fixture.rows[0];
        load_source_conversation(&fixture.home, entry).unwrap();
        fs::remove_file(&entry.source_path).unwrap();
        assert!(load_source_conversation(&fixture.home, entry).is_err());
    }

    #[test]
    fn reader_source_cache_reparses_corrupt_derived_bytes() {
        let fixture = Fixture::new();
        let entry = &fixture.rows[0];
        let (cold, _) = load_source_conversation(&fixture.home, entry).unwrap();
        let root = fixture.home.join("reader-conversations-v1");
        let slot = root.join(
            source_slot_name(&SourceRow {
                entry: entry.clone(),
                state: SourceState::Missing,
            })
            .unwrap(),
        );
        fs::write(slot, b"{invalid derived cache").unwrap();
        let (recovered, reused) = load_source_conversation(&fixture.home, entry).unwrap();
        assert!(!reused);
        assert_eq!(digest(&cold).unwrap(), digest(&recovered).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn reader_source_cache_detects_root_retarget_after_initial_validation() {
        let fixture = Fixture::new();
        let root = fixture.home.join("reader-conversations-v1");
        fs::create_dir(&root).unwrap();
        let home = fixture.home.canonicalize().unwrap();
        let identity = fs::symlink_metadata(&root).unwrap();
        validate_reader_root(&root, &home, &identity).unwrap();
        let previous = fixture.home.join("reader-conversations-previous");
        fs::rename(&root, &previous).unwrap();
        std::os::unix::fs::symlink(&fixture.root, &root).unwrap();
        assert!(validate_reader_root(&root, &home, &identity).is_err());
        fs::remove_file(&root).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(validate_reader_root(&root, &home, &identity).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn reader_source_cache_rejects_a_symlinked_root() {
        let fixture = Fixture::new();
        std::os::unix::fs::symlink(&fixture.root, fixture.home.join("reader-conversations-v1"))
            .unwrap();
        assert!(load_source_conversation(&fixture.home, &fixture.rows[0]).is_err());
    }

    #[test]
    fn warm_feed_skips_parsing_and_changed_source_reuses_other_session() {
        let fixture = Fixture::new();
        let (cold, stats) = fixture.load(false);
        assert!(!cold.is_empty());
        assert_eq!(stats.source_sessions_parsed, 2);
        let (warm, stats) = fixture.load(false);
        assert!(stats.feed_cache_hit);
        assert_eq!(stats.source_sessions_parsed, 0);
        assert_eq!(stats.source_sessions_reused, 2);
        assert_eq!(digest(&cold).unwrap(), digest(&warm).unwrap());
        fs::write(&fixture.rows[0].source_path, "DECISION: preserve a changed source in src/new.rs\nWHY: changed intent must be visible.\n").unwrap();
        let (changed, stats) = fixture.load(false);
        assert!(!stats.feed_cache_hit);
        assert_eq!(stats.source_sessions_parsed, 1);
        assert_eq!(stats.source_sessions_reused, 1);
        assert_ne!(digest(&cold).unwrap(), digest(&changed).unwrap());
        let (rebuilt, stats) = fixture.load(true);
        assert_eq!(stats.source_sessions_parsed, 2);
        assert!(!stats.feed_cache_hit);
        assert_eq!(digest(&changed).unwrap(), digest(&rebuilt).unwrap());
    }

    #[test]
    fn catalog_removal_prunes_only_exact_obsolete_regular_source_slots() {
        let mut fixture = Fixture::new();
        fixture.load(false);
        let removed_slot = fixture.source_slot(&fixture.rows[0]);
        let retained_slot = fixture.source_slot(&fixture.rows[1]);
        assert!(removed_slot.is_file());
        assert!(retained_slot.is_file());

        let stale_exact = fixture
            .root
            .join(format!("catalog-source-v1-{}.json", "a".repeat(64)));
        let malformed_name = fixture.root.join("catalog-source-v1-not-a-hash.json");
        let unrelated = fixture.root.join("operator-note.txt");
        let public_overlay = fixture.root.join("ov1-public-retained.json");
        for path in [&stale_exact, &malformed_name, &unrelated, &public_overlay] {
            fs::write(path, "sentinel").unwrap();
        }
        #[cfg(unix)]
        let stale_symlink = {
            let path = fixture
                .root
                .join(format!("catalog-source-v1-{}.json", "b".repeat(64)));
            std::os::unix::fs::symlink(&unrelated, &path).unwrap();
            path
        };

        fixture.rows.remove(0);
        fixture.write_catalog();
        fixture.load(false);
        assert!(!removed_slot.exists());
        assert!(retained_slot.is_file());
        assert!(!stale_exact.exists());
        assert_eq!(fs::read_to_string(malformed_name).unwrap(), "sentinel");
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "sentinel");
        assert_eq!(fs::read_to_string(public_overlay).unwrap(), "sentinel");
        #[cfg(unix)]
        assert!(
            fs::symlink_metadata(stale_symlink)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn cache_owner_mismatch_fails_closed_before_source_slot_use() {
        let fixture = Fixture::new();
        fixture.load(false);
        let marker = fixture.root.join("catalog-cache-owner-v1.json");
        let wrong = CacheOwner {
            schema: CACHE_OWNER_SCHEMA.to_owned(),
            repo_id: "other/repo".to_owned(),
            canonical_home_digest: "wrong-home".to_owned(),
        };
        atomic_write_json(&marker, &wrong).unwrap();
        let error = claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap_err();
        assert!(error.to_string().contains("owner mismatch"));
        assert!(fixture.source_slot(&fixture.rows[0]).is_file());
    }

    #[test]
    fn established_cache_owner_checks_do_not_mutate_lock_or_holder() {
        let fixture = Fixture::new();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        let lock = fixture.root.join("catalog-cache-owner.lock");
        let holder = fixture.root.join("catalog-cache-owner.lock.holder");
        let marker = fixture.root.join("catalog-cache-owner-v1.json");
        let lock_bytes = fs::read(&lock).unwrap();
        let lock_modified = fs::metadata(&lock).unwrap().modified().unwrap();
        let marker_bytes = fs::read(&marker).unwrap();
        // Existing exclusive-owner diagnostics are independent of an ordinary
        // reader. The old per-source exclusive claim overwrote this sidecar.
        fs::write(&holder, b"preserve exclusive holder diagnostics").unwrap();
        for _ in 0..3 {
            claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        }
        assert_eq!(fs::read(&lock).unwrap(), lock_bytes);
        assert_eq!(
            fs::metadata(&lock).unwrap().modified().unwrap(),
            lock_modified
        );
        assert_eq!(fs::read(&marker).unwrap(), marker_bytes);
        assert_eq!(
            fs::read(&holder).unwrap(),
            b"preserve exclusive holder diagnostics"
        );
    }

    #[test]
    fn malformed_side_index_is_strict_and_never_overwritten_as_a_cache_miss() {
        let fixture = Fixture::new();
        claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        let side_index = fixture.root.join("side-index.json");
        let output = fixture.root.join("ov1-existing.json");
        let malformed = b"{\"schema\":\"aicx.overlay.side_index.v1\"";
        fs::write(&side_index, malformed).unwrap();
        fs::write(&output, b"existing output").unwrap();
        let error = super::super::read_side_index(&side_index, "Loctree/aicx").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("protected overlay registry side-index")
        );
        assert!(
            !error
                .to_string()
                .contains(&fixture.home.to_string_lossy().to_string())
        );
        assert_eq!(fs::read(&side_index).unwrap(), malformed);
        assert_eq!(fs::read(&output).unwrap(), b"existing output");
    }

    #[test]
    fn shared_root_owner_claim_is_serialized_and_has_one_coherent_winner() {
        use std::sync::{Arc, Barrier};
        let fixture = Fixture::new();
        let other_home = fixture.temp_root.join("other-home");
        fs::create_dir_all(&other_home).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let spawn = |home: PathBuf, repo: &'static str| {
            let root = fixture.root.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                claim_cache_owner(&root, &home, repo)
            })
        };
        let first = spawn(fixture.home.clone(), "Loctree/aicx");
        let second = spawn(other_home.clone(), "Other/repo");
        barrier.wait();
        let results = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);

        let marker: CacheOwner = read_json_strict(
            &fixture.root,
            &fixture.root.join("catalog-cache-owner-v1.json"),
            "cache-owner",
        )
        .unwrap()
        .unwrap();
        let winner_is_first = marker.repo_id == "Loctree/aicx";
        assert!(winner_is_first || marker.repo_id == "Other/repo");
        let winner_home = if winner_is_first {
            fixture.home.canonicalize().unwrap()
        } else {
            other_home.canonicalize().unwrap()
        };
        assert_eq!(
            marker.canonical_home_digest,
            digest(&(CACHE_OWNER_SCHEMA, winner_home.to_string_lossy().as_ref())).unwrap()
        );
    }

    #[test]
    fn unowned_matching_source_slot_is_not_adopted_or_deleted() {
        let fixture = Fixture::new();
        let slot = fixture
            .root
            .join(format!("catalog-source-v1-{}.json", "c".repeat(64)));
        fs::write(&slot, "unowned private cache").unwrap();
        let error = claim_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap_err();
        assert!(error.to_string().contains("no valid owner marker"));
        assert_eq!(fs::read_to_string(slot).unwrap(), "unowned private cache");
        assert!(!fixture.root.join("catalog-cache-owner-v1.json").exists());
    }

    #[test]
    fn legacy_root_without_source_slots_can_establish_owner_and_keep_outputs() {
        let fixture = Fixture::new();
        let public_overlay = fixture.root.join("ov1-existing.json");
        let identity_index = fixture.root.join("side-index.json");
        fs::write(&public_overlay, "public output").unwrap();
        fs::write(&identity_index, "identity registry").unwrap();
        let before = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        ensure_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        prune_obsolete_source_slots(&fixture.root, &before).unwrap();
        assert_eq!(fs::read_to_string(public_overlay).unwrap(), "public output");
        assert_eq!(
            fs::read_to_string(identity_index).unwrap(),
            "identity registry"
        );
        assert!(fixture.root.join("catalog-cache-owner-v1.json").is_file());
    }

    #[test]
    fn missing_source_prunes_its_cleaned_conversation_slot() {
        let fixture = Fixture::new();
        fixture.load(false);
        let source = PathBuf::from(&fixture.rows[0].source_path);
        let obsolete_slot = fixture.source_slot(&fixture.rows[0]);
        assert!(obsolete_slot.is_file());
        fs::remove_file(&source).unwrap();
        fixture.load(false);
        assert!(!obsolete_slot.exists());
        assert!(
            !source.exists(),
            "cleanup must not recreate or touch the source"
        );
    }

    #[test]
    fn source_path_replacement_prunes_old_slot_and_keeps_new_slot() {
        let mut fixture = Fixture::new();
        fixture.load(false);
        let old_slot = fixture.source_slot(&fixture.rows[0]);
        let old_source = PathBuf::from(&fixture.rows[0].source_path);
        let new_source = fixture.home.join("replacement-source.log");
        fs::copy(&old_source, &new_source).unwrap();
        fixture.rows[0].source_path = new_source.to_string_lossy().into_owned();
        let new_slot = fixture.source_slot(&fixture.rows[0]);
        fixture.write_catalog();
        fixture.load(false);
        assert!(!old_slot.exists());
        assert!(new_slot.is_file());
        assert!(
            old_source.is_file(),
            "cleanup must never delete user sources"
        );
        assert!(new_source.is_file());
    }

    #[test]
    fn cached_feed_matches_original_full_history_lane_extraction() {
        let mut fixture = Fixture::new();
        for (number, row) in fixture.rows.iter_mut().enumerate() {
            row.agent = "codex".to_owned();
            let messages = [
                serde_json::json!({"timestamp":"2026-09-03T10:00:00Z", "type":"session_meta",
                    "payload":{"id":row.session_id,"cwd":row.cwd,"source":"cli"}}),
                serde_json::json!({"timestamp":"2026-09-03T10:00:01Z", "type":"response_item",
                    "payload":{"type":"message","role":"user","content":[{"type":"input_text",
                    "text":format!("DECISION: preserve original evidence in src/source-{number}.rs. WHY: full history must remain recoverable.")}]}}),
                serde_json::json!({"timestamp":"2026-09-03T10:00:02Z", "type":"response_item",
                    "payload":{"type":"message","role":"assistant","content":[{"type":"output_text",
                    "text":format!("DECISION: retain durable source identity in src/agent-source-{number}.rs. WHY: unchanged evidence must keep stable references.")}]}}),
            ];
            fs::write(
                &row.source_path,
                messages
                    .iter()
                    .map(|value| serde_json::to_string(value).unwrap())
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n",
            )
            .unwrap();
        }
        fixture.write_catalog();
        let mut records = Vec::new();
        for frame_kind in [FrameKind::UserMsg, FrameKind::AgentReply] {
            let config = IntentsConfig {
                project: "Loctree/aicx".to_owned(),
                hours: 0,
                strict: false,
                min_confidence: None,
                kind_filter: None,
                frame_kind: Some(frame_kind),
                live: false,
            };
            let lane =
                extract_intents_from_root_at_with_stats(&config, &fixture.home, chrono::Utc::now())
                    .unwrap()
                    .records;
            assert!(
                !lane.is_empty(),
                "equivalence requires nonempty {frame_kind:?} lane"
            );
            records.extend(lane);
        }
        let original = deduplicated_catalog_feed(records, "Loctree/aicx");
        let (actual, _) = fixture.load(false);
        assert_eq!(digest(&original).unwrap(), digest(&actual).unwrap());
    }

    #[test]
    fn missing_source_drops_claims_and_reappearance_invalidates_warm_feed() {
        let fixture = Fixture::new();
        fixture.load(false);
        let source = &fixture.rows[0].source_path;
        let body = fs::read(source).unwrap();
        fs::remove_file(source).unwrap();
        let (missing, stats) = fixture.load(false);
        assert!(!stats.feed_cache_hit);
        assert_eq!(stats.source_sessions_parsed, 0);
        assert!(missing.iter().all(|item| item.session_id != "session-0"));
        assert!(fixture.load(false).1.feed_cache_hit);
        fs::write(source, body).unwrap();
        let (restored, stats) = fixture.load(false);
        assert!(!stats.feed_cache_hit);
        assert_eq!(stats.source_sessions_parsed, 1);
        assert!(restored.iter().any(|item| item.session_id == "session-0"));
    }

    #[test]
    fn policy_and_catalog_metadata_invalidate_derived_claims() {
        let mut fixture = Fixture::new();
        fixture.load(false);
        fixture.rows[0].logical_session_id = Some("new-conversation".to_owned());
        fixture.write_catalog();
        let (_, stats) = fixture.load(false);
        assert_eq!(stats.source_sessions_parsed, 1);
        assert_eq!(stats.source_sessions_reused, 1);
        fs::write(fixture.home.join(".aicxignore"), "/repo/aicx-0\n").unwrap();
        let (filtered, stats) = fixture.load(false);
        assert!(!stats.feed_cache_hit);
        assert_eq!(stats.source_sessions_parsed, 2);
        assert!(filtered.iter().all(|item| item.session_id != "session-0"));
        assert!(fixture.load(false).1.feed_cache_hit);
    }

    #[test]
    fn malformed_or_checksum_mismatched_caches_are_rebuilt() {
        let fixture = Fixture::new();
        let (expected, _) = fixture.load(false);
        fs::write(fixture.root.join("catalog-feed-v1.json"), "{broken").unwrap();
        let row = &fixture.rows[0];
        let slot = digest(&(&row.agent, &row.session_id, &row.source_path)).unwrap();
        let source_cache = fixture.root.join(format!("catalog-source-v1-{slot}.json"));
        let mut saved: ConversationCache =
            read_json(&fixture.root, &source_cache).unwrap().unwrap();
        saved.frames[0].message = "DECISION: inject an untrusted cached claim".to_owned();
        atomic_write_json(&source_cache, &saved).unwrap();
        let (rebuilt, stats) = fixture.load(false);
        assert_eq!(stats.source_sessions_parsed, 1);
        assert_eq!(stats.source_sessions_reused, 1);
        assert_eq!(digest(&expected).unwrap(), digest(&rebuilt).unwrap());
    }

    #[test]
    fn mutation_between_snapshots_is_not_publishable() {
        let fixture = Fixture::new();
        let before = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        fs::write(&fixture.rows[0].source_path, "new source body").unwrap();
        let after = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        assert!(ensure_unchanged(&before, &after).is_err());
    }

    #[test]
    fn closing_check_allows_a_fingerprint_change_and_rejects_a_lost_source() {
        let fixture = Fixture::new();
        let before = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        let mut appended = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        match &mut appended.rows[0].state {
            SourceState::Ready { fingerprint, .. } => fingerprint.len += 1,
            other => panic!("expected a readable source, got {other:?}"),
        }
        ensure_catalog_unchanged(&before, &appended)
            .expect("a fingerprint change is a live append, not a failed access check");

        let mut lost = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        lost.rows[0].state = SourceState::Missing;
        assert!(
            ensure_catalog_unchanged(&before, &lost).is_err(),
            "a source that disappears before publication must not keep its claims"
        );

        let mut denied = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        denied.rows[0].state = SourceState::Unavailable {
            reason: "left the allowlist".to_owned(),
        };
        assert!(ensure_catalog_unchanged(&before, &denied).is_err());

        let mut moved = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        match &mut moved.rows[0].state {
            SourceState::Ready { path, .. } => {
                let relocated = path.with_file_name("relocated.log");
                *path = relocated;
            }
            other => panic!("expected a readable source, got {other:?}"),
        }
        assert!(
            ensure_catalog_unchanged(&before, &moved).is_err(),
            "a resolved-path change is not a live append"
        );

        let mut policy = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        policy.policy.push('x');
        assert!(ensure_catalog_unchanged(&before, &policy).is_err());

        let mut truncated = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        match &mut truncated.rows[0].state {
            SourceState::Ready { fingerprint, .. } => fingerprint.len = 0,
            other => panic!("expected a readable source, got {other:?}"),
        }
        let truncated_error = ensure_catalog_unchanged(&before, &truncated)
            .expect_err("a shorter file is not an append");
        assert!(
            format!("{truncated_error:#}").contains("truncated or replaced"),
            "{truncated_error:#}"
        );

        let mut replaced = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        match &mut replaced.rows[0].state {
            SourceState::Ready { fingerprint, .. } => {
                fingerprint.len += 1;
                fingerprint.platform_identity[0] = fingerprint.platform_identity[0].wrapping_add(1);
            }
            other => panic!("expected a readable source, got {other:?}"),
        }
        let replaced_error = ensure_catalog_unchanged(&before, &replaced)
            .expect_err("a new file identity is not an append");
        assert!(
            format!("{replaced_error:#}").contains("truncated or replaced"),
            "{replaced_error:#}"
        );

        let mut workspace = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        match &mut workspace.rows[0].state {
            SourceState::Ready { fingerprint, .. } => {
                fingerprint.workspace_sidecar = Some("absent".to_owned());
            }
            other => panic!("expected a readable source, got {other:?}"),
        }
        let workspace_error = ensure_catalog_unchanged(&before, &workspace)
            .expect_err("a workspace sidecar change is not an append");
        assert!(
            format!("{workspace_error:#}").contains("sidecar changed"),
            "{workspace_error:#}"
        );

        let mut wal = snapshot(&fixture.home, "Loctree/aicx").unwrap();
        match &mut wal.rows[0].state {
            SourceState::Ready { fingerprint, .. } => {
                fingerprint.wal_sidecar = Some(WalSidecar {
                    present: true,
                    len: 32,
                    identity: vec![7, 9],
                    header: None,
                    frames: None,
                });
            }
            other => panic!("expected a readable source, got {other:?}"),
        }
        let wal_error = ensure_catalog_unchanged(&before, &wal)
            .expect_err("a wal sidecar change is not an append");
        assert!(
            format!("{wal_error:#}").contains("sidecar changed"),
            "{wal_error:#}"
        );
    }

    #[test]
    fn restated_source_is_an_append_only_at_the_same_path() {
        let was = ready_state("/tmp/session.log", 10);
        let appended = ready_state("/tmp/session.log", 11);
        assert!(
            restated_ready_source(&was, &appended, "session.log").expect("same path"),
            "a fingerprint change at the same path is a live append"
        );
        assert!(
            !restated_ready_source(&was, &was, "session.log").expect("unchanged"),
            "an unchanged re-stat is not a busy writer"
        );
        let moved = ready_state("/tmp/other.log", 10);
        let moved_error = restated_ready_source(&was, &moved, "session.log")
            .expect_err("a new resolved path is not an append");
        assert!(format!("{moved_error:#}").contains("resolved path"));
        let missing = restated_ready_source(&was, &SourceState::Missing, "session.log")
            .expect_err("a missing source is not an append");
        assert!(format!("{missing:#}").contains("no longer readable"));
        let truncated = ready_state("/tmp/session.log", 9);
        let truncated_error = restated_ready_source(&was, &truncated, "session.log")
            .expect_err("a shorter file is not an append");
        assert!(format!("{truncated_error:#}").contains("truncated or replaced"));
        let mut replaced = ready_state("/tmp/session.log", 12);
        if let SourceState::Ready { fingerprint, .. } = &mut replaced {
            fingerprint.platform_identity[0] = 8;
        }
        let replaced_error = restated_ready_source(&was, &replaced, "session.log")
            .expect_err("a new file identity is not an append");
        assert!(format!("{replaced_error:#}").contains("truncated or replaced"));

        let mut workspace = ready_state("/tmp/session.log", 12);
        if let SourceState::Ready { fingerprint, .. } = &mut workspace {
            fingerprint.workspace_sidecar = Some("other-cwd".to_owned());
        }
        let workspace_error = restated_ready_source(&was, &workspace, "session.log")
            .expect_err("a workspace edit is not an append");
        assert!(format!("{workspace_error:#}").contains("sidecar changed"));

        let mut wal = ready_state("/tmp/session.log", 12);
        if let SourceState::Ready { fingerprint, .. } = &mut wal {
            fingerprint.wal_sidecar = Some(WalSidecar {
                present: true,
                len: 8,
                identity: vec![7, 9],
                header: None,
                frames: None,
            });
        }
        let wal_error = restated_ready_source(&was, &wal, "session.log")
            .expect_err("a longer wal is not an append");
        assert!(format!("{wal_error:#}").contains("sidecar changed"));

        let header = WalSidecar {
            present: true,
            len: 32,
            identity: vec![1, 2],
            header: Some("aa".to_owned()),
            frames: Some("frame-a".to_owned()),
        };
        let mut was_header = ready_state("/tmp/session.log", 10);
        let mut rewritten = ready_state("/tmp/session.log", 10);
        if let SourceState::Ready { fingerprint, .. } = &mut was_header {
            fingerprint.wal_sidecar = Some(header.clone());
        }
        if let SourceState::Ready { fingerprint, .. } = &mut rewritten {
            let mut header = header;
            header.header = Some("bb".to_owned());
            fingerprint.wal_sidecar = Some(header);
        }
        let header_error = restated_ready_source(&was_header, &rewritten, "session.log")
            .expect_err("a same-length wal header rewrite is not an append");
        assert!(format!("{header_error:#}").contains("sidecar changed"));

        let mut frame_rewrite = rewritten;
        if let SourceState::Ready { fingerprint, .. } = &mut frame_rewrite
            && let Some(wal) = fingerprint.wal_sidecar.as_mut()
        {
            wal.header = Some("aa".to_owned());
            wal.frames = Some("frame-b".to_owned());
        }
        let frame_error = restated_ready_source(&was_header, &frame_rewrite, "session.log")
            .expect_err("a wal frame rewrite at the same header is not an append");
        assert!(format!("{frame_error:#}").contains("sidecar changed"));

        let mut edited = ready_state("/tmp/session.log", 10);
        if let SourceState::Ready { fingerprint, .. } = &mut edited {
            fingerprint.modified_ns = 2;
        }
        let edited_error = restated_ready_source(&was, &edited, "session.log")
            .expect_err("a same-length edit is not an append");
        assert!(format!("{edited_error:#}").contains("truncated or replaced"));
        let mut grown = ready_state("/tmp/session.log", 11);
        if let SourceState::Ready { fingerprint, .. } = &mut grown {
            fingerprint.modified_ns = 2;
            fingerprint.platform_identity.extend([3, 4]);
        }
        assert!(
            restated_ready_source(&was, &grown, "session.log").expect("a longer file"),
            "an append may move mtime and ctime"
        );
    }

    fn ready_state(path: &str, len: u64) -> SourceState {
        SourceState::Ready {
            path: PathBuf::from(path),
            fingerprint: Box::new(SourceFingerprint {
                len,
                modified_ns: 1,
                created_ns: None,
                platform_identity: vec![7, 9],
                bundle_fingerprint: None,
                workspace_sidecar: None,
                wal_sidecar: None,
            }),
        }
    }

    #[test]
    fn catalog_refresh_hides_absent_claims_and_retains_reappearing_identity() {
        let fixture = Fixture::new();
        let (mut feed, _) = fixture.load(false);
        let (initial, _, _) =
            super::super::update_side_index(None, &feed, "Loctree/aicx", "rev1", "test", true)
                .unwrap();
        feed.retain(|item| item.session_id == "session-1");
        assert!(!feed.is_empty());
        for item in &mut feed {
            item.valid_from = "2026-09-04T00:00:00Z".to_owned();
        }
        let (updated, added, _) = super::super::update_side_index(
            Some(initial.clone()),
            &feed,
            "Loctree/aicx",
            "rev2",
            "test",
            true,
        )
        .unwrap();
        assert_eq!(added, 0);
        assert!(!updated.entries.is_empty());
        let active = super::super::active_side_index_entries(
            &updated,
            &feed,
            super::super::OverlayFeedSource::Catalog,
            false,
        );
        for entry in active {
            assert_eq!(entry.session_id, "session-1");
            assert_eq!(entry.valid_from, "2026-09-04T00:00:00Z");
            assert!(
                initial
                    .entries
                    .iter()
                    .any(|old| old.intent_id == entry.intent_id)
            );
        }
        let (restored_feed, _) = fixture.load(false);
        let (restored, added, _) = super::super::update_side_index(
            Some(updated),
            &restored_feed,
            "Loctree/aicx",
            "rev1",
            "test",
            true,
        )
        .unwrap();
        assert_eq!(added, 0, "reappearing claims must reactivate existing IDs");
        let original_ids: Vec<_> = initial
            .entries
            .iter()
            .map(|entry| entry.intent_id.clone())
            .collect();
        let restored_ids: Vec<_> = super::super::active_side_index_entries(
            &restored,
            &restored_feed,
            super::super::OverlayFeedSource::Catalog,
            false,
        )
        .iter()
        .map(|entry| entry.intent_id.clone())
        .collect();
        assert_eq!(original_ids, restored_ids);
    }

    #[test]
    fn output_revision_changes_for_temporal_authority_and_turn_metadata() {
        let fixture = Fixture::new();
        let (feed, _) = fixture.load(false);
        let baseline = super::super::catalog_feed_revision(&feed);
        for field in ["valid_from", "authority", "turn_idx"] {
            let mut changed = feed.clone();
            match field {
                "valid_from" => changed[0].valid_from = "2026-09-04T00:00:00Z".to_owned(),
                "authority" => changed[0].authority = "different_authority".to_owned(),
                _ => changed[0].turn_idx += 1,
            }
            assert_eq!(changed[0].evidence_event_id, feed[0].evidence_event_id);
            assert_ne!(
                baseline,
                super::super::catalog_feed_revision(&changed),
                "field={field}"
            );
        }
    }

    #[test]
    fn residual_fallback_retires_catalog_claims_without_erasing_residual_history() {
        let fixture = Fixture::new();
        let (mut feed, _) = fixture.load(false);
        let mut old_c6 = feed[0].clone();
        old_c6.evidence_event_id = "ev1:old-c6".to_owned();
        feed.push(old_c6.clone());
        let (initial, _, _) =
            super::super::update_side_index(None, &feed, "Loctree/aicx", "before", "test", true)
                .unwrap();
        let side_path = fixture.root.join("side-index.json");
        atomic_write_json(&side_path, &initial).unwrap();
        let previous = super::super::read_side_index(&side_path, "Loctree/aicx").unwrap();
        let mut new_c6 = old_c6;
        new_c6.evidence_event_id = "ev1:new-c6".to_owned();
        let (updated, _, _) = super::super::update_side_index(
            previous,
            std::slice::from_ref(&new_c6),
            "Loctree/aicx",
            "after",
            "test",
            false,
        )
        .unwrap();
        let active = super::super::active_side_index_entries(
            &updated,
            std::slice::from_ref(&new_c6),
            super::super::OverlayFeedSource::ResidualC6,
            false,
        );
        assert!(
            active
                .iter()
                .all(|entry| !entry.evidence_event_id.starts_with("intent1:"))
        );
        assert!(
            active
                .iter()
                .any(|entry| entry.evidence_event_id == "ev1:old-c6")
        );
        assert!(
            active
                .iter()
                .any(|entry| entry.evidence_event_id == "ev1:new-c6")
        );
        let mut rebuilt = updated;
        super::super::retire_absent_residual_claims(&mut rebuilt, std::slice::from_ref(&new_c6));
        assert!(
            rebuilt
                .entries
                .iter()
                .any(|entry| entry.evidence_event_id.starts_with("intent1:")),
            "catalog identity registry must survive residual rebuild"
        );
        let subsequent = super::super::active_side_index_entries(
            &rebuilt,
            std::slice::from_ref(&new_c6),
            super::super::OverlayFeedSource::ResidualC6,
            false,
        );
        assert!(
            subsequent
                .iter()
                .all(|entry| entry.evidence_event_id == "ev1:new-c6"),
            "retired C6 claims must not reappear on a later normal build"
        );
    }

    #[test]
    fn parser_errors_never_publish_a_trusted_feed() {
        let mut fixture = Fixture::new();
        fixture.rows[0].agent = "unsupported-agent".to_owned();
        fixture.write_catalog();
        let (partial, stats) = fixture.load(false);
        assert!(!stats.feed_cache_hit);
        assert!(partial.iter().all(|item| item.session_id != "session-0"));
        assert!(!fixture.root.join("catalog-feed-v1.json").exists());
        let (_, stats) = fixture.load(false);
        assert_eq!(stats.source_sessions_parsed, 1);
        assert_eq!(stats.source_sessions_reused, 1);
        assert!(!stats.feed_cache_hit);
    }

    /// Readable head of the sparse oversized record the bounded-reader tests
    /// write. It names a tool RESULT, which carries no workdir. An over-cap
    /// record nothing identifies could have been a tool call, and that fails
    /// its turn window closed to unattributed: the window's intents are then
    /// withheld, and there would be no feed left to cache.
    const OVERSIZED_RESULT_HEAD: &[u8] = br#"{"timestamp":"2026-09-03T11:59:59Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":""#;

    #[test]
    fn large_settled_projection_is_reused_but_unfinished_tail_is_not() {
        use std::io::{Seek, SeekFrom, Write};
        let mut fixture = Fixture::new();
        fixture.rows.truncate(1);
        fixture.rows[0].agent = "codex".to_owned();
        let path = Path::new(&fixture.rows[0].source_path);
        let mut source = fs::File::create(path).unwrap();
        // A sparse oversized record exercises the real >64MiB dispatch without
        // allocating a giant payload. The bounded reader reports it explicitly.
        source.write_all(OVERSIZED_RESULT_HEAD).unwrap();
        source.set_len(65 * 1024 * 1024).unwrap();
        source.seek(SeekFrom::End(0)).unwrap();
        source.write_all(b"\n").unwrap();
        writeln!(source, "{}", serde_json::json!({
            "timestamp": "2026-09-03T12:00:00Z", "type": "response_item",
            "payload": {"type":"message", "role":"user", "content":[
                {"type":"input_text", "text":"DECISION: retain the large-session intent in src/main.rs"}
            ]}
        })).unwrap();
        source.flush().unwrap();
        drop(source);
        fixture.write_catalog();
        let (cold, stats) = fixture.load(false);
        assert!(!cold.is_empty());
        assert_eq!(stats.source_sessions_parsed, 1);
        let (_, warm) = fixture.load(false);
        assert!(warm.feed_cache_hit);
        assert_eq!(warm.source_sessions_parsed, 0);
        let saved: FeedCache = read_json(&fixture.root, &fixture.root.join("catalog-feed-v1.json"))
            .unwrap()
            .unwrap();
        assert_eq!(saved.coverage_notes.len(), 1);
        assert!(saved.coverage_notes[0].contains("skipped_oversized_records=1"));
        assert!(saved.coverage_notes[0].contains("not CompleteVisible"));

        let mut source = fs::OpenOptions::new().append(true).open(path).unwrap();
        source.write_all(b"{\"timestamp\":").unwrap();
        source.flush().unwrap();
        assert!(!fixture.load(false).1.feed_cache_hit);
        let (_, repeated_partial) = fixture.load(false);
        assert!(!repeated_partial.feed_cache_hit);
        assert_eq!(repeated_partial.source_sessions_parsed, 1);

        source
            .write_all(b"\"2026-09-03T12:00:01Z\",\"type\":\"session_meta\"}\n")
            .unwrap();
        source.flush().unwrap();
        let (repaired, stats) = fixture.load(false);
        assert_eq!(stats.source_sessions_parsed, 1);
        assert_eq!(digest(&cold).unwrap(), digest(&repaired).unwrap());
        assert!(fixture.load(false).1.feed_cache_hit);
    }

    #[test]
    fn inference_from_current_time_cannot_become_trusted_bounded_cache() {
        use std::io::{Seek, SeekFrom, Write};
        let mut fixture = Fixture::new();
        fixture.rows.truncate(1);
        fixture.rows[0].agent = "codex".to_owned();
        let mut source = fs::File::create(&fixture.rows[0].source_path).unwrap();
        source.write_all(OVERSIZED_RESULT_HEAD).unwrap();
        source.set_len(65 * 1024 * 1024).unwrap();
        source.seek(SeekFrom::End(0)).unwrap();
        writeln!(source, "\n{}", serde_json::json!({
            "type":"response_item", "payload":{"type":"message", "role":"user",
            "content":[{"type":"input_text", "text":"DECISION: retain evidence in src/main.rs"}]}
        })).unwrap();
        source.flush().unwrap();
        fixture.write_catalog();
        assert!(!fixture.load(false).0.is_empty());
        assert!(!fixture.root.join("catalog-feed-v1.json").exists());
        assert!(!fixture.load(false).1.feed_cache_hit);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_cache_is_refused_without_reading_or_overwriting_target() {
        let fixture = Fixture::new();
        let outside = fixture.temp_root.join("outside.json");
        fs::write(&outside, "private").unwrap();
        std::os::unix::fs::symlink(&outside, fixture.root.join("catalog-feed-v1.json")).unwrap();
        assert!(load_catalog_feed(&fixture.home, "Loctree/aicx", &fixture.root, false).is_err());
        assert_eq!(fs::read_to_string(outside).unwrap(), "private");
    }

    fn test_overlay_document(repo_id: &str, revision: &str) -> super::super::OverlayDocument {
        super::super::OverlayDocument {
            schema: super::super::OVERLAY_SCHEMA.to_owned(),
            repo_id: repo_id.to_owned(),
            snapshot_commit: "deadbeef".to_owned(),
            anchor_catalog_revision: "acr1:test".to_owned(),
            store_revision: "sr1:test".to_owned(),
            overlay_revision: revision.to_owned(),
            producer_version: env!("CARGO_PKG_VERSION").to_owned(),
            entries: Vec::new(),
            unresolved_attributions: Vec::new(),
        }
    }

    #[test]
    fn prune_superseded_outputs_removes_stale_revisions_and_preserves_siblings() {
        let fixture = Fixture::new();
        ensure_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();

        let rev_a = format!("ov1:{}", "a".repeat(64));
        let rev_b = format!("ov1:{}", "b".repeat(64));
        let doc_a = test_overlay_document("Loctree/aicx", &rev_a);
        let doc_b = test_overlay_document("Loctree/aicx", &rev_b);

        let path_a = fixture.root.join(format!("{rev_a}.json"));
        let path_b = fixture.root.join(format!("{rev_b}.json"));
        let side_index = fixture.root.join("side-index.json");
        let feed_cache = fixture.root.join("catalog-feed-v1.json");
        let source_slot = fixture
            .root
            .join(format!("catalog-source-v1-{}.json", "1".repeat(64)));
        let lock_file = fixture.root.join("producer-deadbeef.lock");
        let holder_file = fixture.root.join("producer-deadbeef.lock.holder");
        let unrelated = fixture.root.join("ov1-existing.json");

        atomic_write_json(&path_a, &doc_a).unwrap();
        atomic_write_json(&path_b, &doc_b).unwrap();
        write_output_receipt(&fixture.root, &doc_b).unwrap();
        fs::write(&side_index, "{}").unwrap();
        fs::write(&feed_cache, "{}").unwrap();
        fs::write(&source_slot, "{}").unwrap();
        fs::write(&lock_file, "").unwrap();
        fs::write(&holder_file, "{}").unwrap();
        fs::write(&unrelated, "keep").unwrap();

        let pruned =
            prune_superseded_outputs(&fixture.root, &fixture.home, "Loctree/aicx", &doc_b).unwrap();
        assert_eq!(pruned, 1);
        assert!(!path_a.exists(), "superseded ov1:<A>.json must be removed");
        assert!(path_b.is_file(), "current ov1:<B>.json must be preserved");
        assert!(fixture.root.join("materialized-output-v1.json").is_file());
        assert!(fixture.root.join("catalog-cache-owner-v1.json").is_file());
        assert!(side_index.is_file());
        assert!(feed_cache.is_file());
        assert!(source_slot.is_file());
        assert!(lock_file.is_file());
        assert!(holder_file.is_file());
        assert_eq!(fs::read_to_string(&unrelated).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn prune_superseded_outputs_never_unlinks_symlinks_or_directories() {
        let fixture = Fixture::new();
        ensure_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();

        let rev_b = format!("ov1:{}", "b".repeat(64));
        let doc_b = test_overlay_document("Loctree/aicx", &rev_b);
        atomic_write_json(&fixture.root.join(format!("{rev_b}.json")), &doc_b).unwrap();
        write_output_receipt(&fixture.root, &doc_b).unwrap();

        let outside = fixture.temp_root.join("outside-target.json");
        fs::write(&outside, "must-survive").unwrap();
        let symlink_ov1 = fixture.root.join("ov1:fake.json");
        std::os::unix::fs::symlink(&outside, &symlink_ov1).unwrap();

        let dir_ov1 = fixture.root.join("ov1:dir.json");
        fs::create_dir_all(dir_ov1.join("nested")).unwrap();
        fs::write(dir_ov1.join("nested/keep.txt"), "keep").unwrap();

        let non_ov1 = fixture.root.join("notes.json");
        fs::write(&non_ov1, "keep").unwrap();

        let pruned =
            prune_superseded_outputs(&fixture.root, &fixture.home, "Loctree/aicx", &doc_b).unwrap();
        assert_eq!(pruned, 0);
        assert!(fs::symlink_metadata(&symlink_ov1).is_ok());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "must-survive");
        assert!(dir_ov1.join("nested/keep.txt").is_file());
        assert!(non_ov1.is_file());
    }

    #[test]
    fn prune_superseded_outputs_refuses_unowned_or_mismatched_owner_roots() {
        let fixture = Fixture::new();
        let rev_a = format!("ov1:{}", "a".repeat(64));
        let rev_b = format!("ov1:{}", "b".repeat(64));
        let doc_a = test_overlay_document("Loctree/aicx", &rev_a);
        let doc_b = test_overlay_document("Loctree/aicx", &rev_b);
        let path_a = fixture.root.join(format!("{rev_a}.json"));
        let path_b = fixture.root.join(format!("{rev_b}.json"));
        atomic_write_json(&path_a, &doc_a).unwrap();
        atomic_write_json(&path_b, &doc_b).unwrap();
        write_output_receipt(&fixture.root, &doc_b).unwrap();

        // 1. Unowned root (missing catalog-cache-owner-v1.json) fails closed.
        let unowned_err =
            prune_superseded_outputs(&fixture.root, &fixture.home, "Loctree/aicx", &doc_b)
                .unwrap_err();
        assert!(unowned_err.to_string().contains("no valid owner marker"));
        assert!(path_a.is_file());

        // 2. Mismatched repo owner fails closed.
        ensure_cache_owner(&fixture.root, &fixture.home, "other/repo").unwrap();
        let mismatch_err =
            prune_superseded_outputs(&fixture.root, &fixture.home, "Loctree/aicx", &doc_b)
                .unwrap_err();
        assert!(mismatch_err.to_string().contains("owner mismatch"));
        assert!(path_a.is_file());

        // 3. Missing/mismatched receipt fails closed even with valid owner.
        fs::remove_file(fixture.root.join("catalog-cache-owner-v1.json")).unwrap();
        ensure_cache_owner(&fixture.root, &fixture.home, "Loctree/aicx").unwrap();
        write_output_receipt(&fixture.root, &doc_a).unwrap();
        let receipt_err =
            prune_superseded_outputs(&fixture.root, &fixture.home, "Loctree/aicx", &doc_b)
                .unwrap_err();
        assert!(
            receipt_err
                .to_string()
                .contains("receipt missing or mismatched")
        );
        assert!(path_a.is_file());
    }
}
