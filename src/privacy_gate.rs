//! Privacy gate seam for MCP read surfaces.
//!
//! Wave A `A0` defines the frozen API below as a behaviour-neutral pass-through
//! stub so Band 1 and Band 2 can evolve disjoint files in parallel. Band 1
//! replaces the stub body with `.aicxignore` + `SourceAllowlist` enforcement.

use std::path::Path;

pub(crate) struct PrivacyGate;

pub(crate) struct PrivacyReceipt {
    pub entries_before: usize,
    pub entries_after: usize,
    /// Distinct hidden checkouts; counted, never named.
    pub hidden_scopes: usize,
}

impl PrivacyGate {
    /// Loads `$AICX_HOME/.aicxignore` and the operator `SourceAllowlist`
    /// once per tool call. An unreadable policy is an error, never "allow".
    pub(crate) fn load(_aicx_home: &Path, _discovery_home: &Path) -> anyhow::Result<Self> {
        Ok(Self)
    }

    /// `SourceAllowlist::resolve_file` succeeds for this path.
    pub(crate) fn admits_source_path(&self, _path: &Path) -> bool {
        true
    }

    /// Source path admitted AND `repo_path` not under a denied prefix.
    pub(crate) fn admits_session(&self, _info: &crate::sessions::SessionInfo) -> bool {
        true
    }

    /// Frame-level filter: the same decision as
    /// `source_index::scope_report_excluding_ignored`.
    pub(crate) fn retain_visible_entries(
        &self,
        entries: &mut Vec<crate::timeline::TimelineEntry>,
    ) -> PrivacyReceipt {
        let entries_before = entries.len();
        entries.retain(|_| true);
        let entries_after = entries.len();
        PrivacyReceipt {
            entries_before,
            entries_after,
            hidden_scopes: 0,
        }
    }
}
