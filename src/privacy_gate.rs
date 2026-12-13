//! Live privacy policy for MCP readers.

use crate::legacy_archive::{RepoPathIgnoreMatcher, load_repo_path_ignore};
use crate::source_path::SourceAllowlist;
use std::path::Path;

pub(crate) struct PrivacyGate {
    ignore: RepoPathIgnoreMatcher,
    source_allow: SourceAllowlist,
}

pub(crate) struct PrivacyReceipt {
    pub entries_before: usize,
    pub entries_after: usize,
    /// Distinct hidden checkouts; counted, never named.
    pub hidden_scopes: usize,
}

impl PrivacyGate {
    /// Loads `$AICX_HOME/.aicxignore` and the operator `SourceAllowlist`
    /// once per tool call. An unreadable policy is an error, never "allow".
    pub(crate) fn load(aicx_home: &Path, discovery_home: &Path) -> anyhow::Result<Self> {
        let ignore = load_repo_path_ignore(aicx_home, discovery_home)?;
        // The allowlist constructor is infallible and tolerates invalid config
        // for its broader callers. Validate the settings before using it here.
        crate::source_path::configured_source_root_for(aicx_home)?;
        crate::source_path::configured_source_isolation_for(aicx_home)?;
        let source_allow = SourceAllowlist::for_operator(discovery_home, aicx_home);
        Ok(Self {
            ignore,
            source_allow,
        })
    }

    pub(crate) fn admits_source_path(&self, path: &Path) -> bool {
        self.source_allow.resolve_file(path).is_ok()
    }

    pub(crate) fn admits_session(&self, info: &crate::sessions::SessionInfo) -> bool {
        self.admits_source_path(&info.source_path)
            && !self.ignore.ignores_cwd(info.repo_path.as_deref())
    }

    pub(crate) fn admits_catalog_entry(&self, entry: &crate::catalog::CatalogEntry) -> bool {
        self.admits_source_path(Path::new(&entry.source_path))
            && !self.ignore.ignores_cwd(entry.cwd.as_deref())
    }

    pub(crate) fn repo_ignore(&self) -> &RepoPathIgnoreMatcher {
        &self.ignore
    }

    pub(crate) fn can_use_reader_cache(&self, aicx_home: &Path) -> anyhow::Result<bool> {
        // The existing reader cache has an OS-home policy key. A tilde rule
        // with a different meaning under the discovery root, or a live
        // `.aicxignore` edit newer than the published parse-state ledger, must
        // bypass the stale index/cache ledger and scan live sources directly.
        if crate::source_index::parse_state_ignore_fingerprint_stale(
            aicx_home,
            &self.ignore.fingerprint(),
        ) {
            return Ok(false);
        }
        let os_home = crate::os_user_home().unwrap_or_else(|| aicx_home.to_path_buf());
        let cache_policy = load_repo_path_ignore(aicx_home, &os_home)?;
        Ok(cache_policy.fingerprint() == self.ignore.fingerprint())
    }

    pub(crate) fn source_allowlist(&self) -> &SourceAllowlist {
        &self.source_allow
    }

    pub(crate) fn retain_visible_intent_sources(
        &self,
        catalog: &[crate::catalog::CatalogEntry],
        extraction: &mut crate::intents::IntentExtraction,
    ) {
        let session_key = |agent: &str, id: &str| (agent.to_owned(), id.to_owned());
        let mut denied: std::collections::BTreeSet<_> = catalog
            .iter()
            .filter(|entry| !self.admits_catalog_entry(entry))
            .map(|entry| session_key(&entry.agent, &entry.session_id))
            .collect();
        denied.extend(
            extraction
                .selection
                .iter()
                .filter(|row| {
                    !self.admits_source_path(Path::new(&row.path))
                        || self.ignore.ignores_cwd(Some(&row.path))
                })
                .map(|row| session_key(&row.agent, &row.session_id)),
        );
        denied.extend(
            extraction
                .mixed_scope
                .iter()
                .filter(|row| row.hidden_scopes > 0 && row.cwds.is_empty())
                .map(|row| session_key(&row.agent, &row.session_id)),
        );
        let visible = |agent: &str, id: &str| !denied.contains(&session_key(agent, id));
        let before = extraction.selection.len();
        extraction
            .selection
            .retain(|row| visible(&row.agent, &row.session_id));
        extraction
            .records
            .retain(|row| visible(&row.agent, &row.session_id));
        extraction
            .mixed_scope
            .retain(|row| visible(&row.agent, &row.session_id));
        extraction
            .unplaced_scope
            .retain(|row| visible(&row.agent, &row.session_id));
        let stats = &mut extraction.stats;
        stats.candidate_count = extraction.records.len();
        stats.mixed_scope_sessions = extraction.mixed_scope.len();
        stats.unplaced_frames = extraction.unplaced_scope.iter().map(|row| row.frames).sum();
        if extraction.selection.len() < before {
            let qualified = extraction.selection.iter().filter(|row| {
                matches!(row.status.as_str(), "qualified" | "unbounded_unknown_time")
            });
            stats.scanned_count = stats.scanned_count.min(qualified.clone().count());
            stats.live_sessions = stats
                .live_sessions
                .min(qualified.filter(|row| !row.admitted).count());
            stats.legacy_scope_unproven = extraction
                .selection
                .iter()
                .filter(|row| row.status == "legacy_scope_unproven")
                .count();
            stats.matched_project_buckets.retain(|bucket| {
                extraction
                    .selection
                    .iter()
                    .any(|row| row.catalog_project.as_deref() == Some(bucket.as_str()))
                    || extraction
                        .records
                        .iter()
                        .any(|record| &record.project == bucket)
            });
        }
    }

    pub(crate) fn retain_visible_entries(
        &self,
        entries: &mut Vec<crate::timeline::TimelineEntry>,
    ) -> PrivacyReceipt {
        let entries_before = entries.len();
        let report = crate::source_index::scope_report_excluding_ignored(entries, &self.ignore);
        PrivacyReceipt {
            entries_before,
            entries_after: entries.len(),
            hidden_scopes: report.hidden_scopes,
        }
    }
}
