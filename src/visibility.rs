//! Shared fail-closed visibility gate for AICX reads and exports.
//!
//! Every corpus read surface (CLI, MCP, dashboard, utterances, continuity,
//! sessions) and every export command (`conversations`, `extract`, legacy
//! extraction) loads `.aicxignore` through [`VisibilityPolicy`] so both
//! store-relative rules and filesystem checkout/source rules fail closed on
//! read, encoding, or syntax errors and apply identical exclusion semantics.
//!
//! Generation-backed search/steer policy-fingerprint protection in
//! `search_engine.rs` stays in place alongside this gate.

use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::legacy_archive::{
    RepoPathIgnoreMatcher, StoreIgnoreMatcher, aicxignore_exclusion_error, load_ignore_matcher_at,
    load_repo_path_ignore,
};
use crate::sessions::SessionInfo;

/// Unified fail-closed `.aicxignore` policy covering both legacy store cards
/// and live session checkout / source paths.
#[derive(Debug, Clone)]
pub struct VisibilityPolicy {
    aicx_home: PathBuf,
    store: StoreIgnoreMatcher,
    repo: RepoPathIgnoreMatcher,
}

impl VisibilityPolicy {
    /// Load both store-relative and checkout/source `.aicxignore` matchers for
    /// `aicx_home` and `user_home`. Fails closed if `.aicxignore` is
    /// unreadable, non-UTF-8, a dangling symlink, or contains invalid syntax.
    pub fn load_at(aicx_home: &Path, user_home: &Path) -> Result<Self> {
        let store = load_ignore_matcher_at(aicx_home)?;
        let repo = load_repo_path_ignore(aicx_home, user_home)?;
        Ok(Self {
            aicx_home: aicx_home.to_path_buf(),
            store,
            repo,
        })
    }

    /// Load the visibility policy for an explicit `aicx_home`, resolving
    /// `user_home` from the OS home directory (falling back to `aicx_home`).
    pub fn load_for_home(aicx_home: &Path) -> Result<Self> {
        let user_home = crate::os_user_home().unwrap_or_else(|| aicx_home.to_path_buf());
        Self::load_at(aicx_home, &user_home)
    }

    /// Resolve the active `$AICX_HOME` without creating it on disk and load
    /// its fail-closed visibility policy.
    pub fn load_active() -> Result<Self> {
        let aicx_home = crate::aicx_home::resolve()?;
        Self::load_for_home(&aicx_home)
    }

    pub fn aicx_home(&self) -> &Path {
        &self.aicx_home
    }

    pub fn store_matcher(&self) -> &StoreIgnoreMatcher {
        &self.store
    }

    pub fn repo_matcher(&self) -> &RepoPathIgnoreMatcher {
        &self.repo
    }

    pub fn is_repo_empty(&self) -> bool {
        self.repo.is_empty()
    }

    /// True when a legacy store artifact path under `$AICX_HOME` is hidden by
    /// `.aicxignore` (relative store glob or absolute path rule).
    pub fn is_store_path_hidden(&self, path: &Path) -> bool {
        self.store.is_ignored(path) || self.repo.ignores_cwd(Some(&path.to_string_lossy()))
    }

    /// True when a session is excluded by its checkout path (`cwd`) or source
    /// file path.
    pub fn is_session_hidden(&self, cwd: Option<&str>, source_path: Option<&str>) -> bool {
        self.repo.ignores_session(cwd, source_path)
    }

    /// True when a discovered [`SessionInfo`] is excluded by `.aicxignore`.
    pub fn is_session_info_hidden(&self, info: &SessionInfo) -> bool {
        crate::sessions::session_is_ignored(&self.repo, info)
    }

    /// True when a concrete source file path is excluded by `.aicxignore`.
    pub fn is_source_path_hidden(&self, source_path: &Path) -> bool {
        self.repo.ignores_cwd(Some(&source_path.to_string_lossy()))
    }

    /// True when a checkout path (`cwd`) is excluded by `.aicxignore`.
    pub fn is_cwd_hidden(&self, cwd: Option<&str>) -> bool {
        self.repo.ignores_cwd(cwd)
    }

    /// Standard refusal error for an explicitly targeted hidden session or
    /// file, stating that `.aicxignore` excludes it and how to adjust the rule.
    pub fn exclusion_error(&self, target_kind: &str) -> anyhow::Error {
        aicxignore_exclusion_error(&self.aicx_home, target_kind)
    }

    /// Filter timeline frames against `.aicxignore` (preserving public frames
    /// in mixed sessions) and return the scope report with hidden scope count.
    #[cfg(feature = "app")]
    pub fn filter_frames(
        &self,
        frames: &mut Vec<crate::timeline::TimelineEntry>,
        session_cwd: Option<&str>,
    ) -> crate::extraction::conversation::ScopeReport {
        crate::source_index::filter_ignored_frames_with_session_cwd(frames, session_cwd, &self.repo)
    }

    /// Filter hidden segments and turns from a parsed [`SessionModel`] (used by
    /// `--brief` distillation), returning the number of removed turns.
    #[cfg(feature = "app")]
    pub fn filter_session_model(&self, model: &mut aicx_parser::engine::SessionModel) -> usize {
        if self.repo.is_empty() {
            return 0;
        }
        let session_cwd = match &model.provenance.cwd {
            aicx_parser::engine::Known::Value(cwd) => Some(cwd.as_str()),
            _ => None,
        };
        let session_cwd_ignored = self.repo.ignores_cwd(session_cwd);
        let mut hidden_segments = std::collections::HashSet::new();
        for segment in &model.segments {
            let seg_cwd = match &segment.cwd {
                aicx_parser::engine::Known::Value(cwd) => Some(cwd.as_str()),
                _ => None,
            };
            let has_explicit = segment
                .scope_root
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
                || seg_cwd.is_some_and(|p| !p.trim().is_empty())
                || segment.scope_workdirs.iter().any(|p| !p.trim().is_empty());
            let denied = segment
                .scope_root
                .as_deref()
                .into_iter()
                .chain(seg_cwd)
                .chain(segment.scope_workdirs.iter().map(String::as_str))
                .any(|path| self.repo.ignores_cwd(Some(path)))
                || (!has_explicit && session_cwd_ignored);
            if denied {
                hidden_segments.insert(segment.segment_id);
            }
        }
        let before = model.turns.len();
        model
            .turns
            .retain(|turn| !hidden_segments.contains(&turn.segment_id));
        model
            .segments
            .retain(|segment| !hidden_segments.contains(&segment.segment_id));
        if session_cwd_ignored {
            model.provenance.cwd = aicx_parser::engine::Known::unknown();
        }
        before.saturating_sub(model.turns.len())
    }
}
