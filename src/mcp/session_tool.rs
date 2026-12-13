//! MCP `aicx_session` tool router seam.
//!
//! Separated from `src/mcp.rs` in Wave A `A0` so Band 2 owns `SessionParams`
//! and the `aicx_session` handler without colliding with Band 1 edits to
//! `src/mcp.rs`.

use rmcp::schemars::{self, JsonSchema};
use rmcp::{
    ErrorData as McpError, handler::server::wrapper::Parameters, model::*, tool, tool_router,
};
use serde::Deserialize;

use crate::mcp_session;

use super::{AicxMcpServer, validate_string_len};

fn default_session_conversation() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SessionParams {
    /// Session id or unique prefix. Ambiguous prefixes fail closed with candidates.
    pub session: String,
    /// Optional agent so a shared prefix is not searched across every runtime.
    pub agent: Option<String>,
    /// Include the conversation extract (default true). Metadata is always returned.
    /// Paging parameters require it.
    #[serde(default = "default_session_conversation")]
    pub conversation: bool,
    /// Keep only user turns in the extract.
    #[serde(default)]
    pub user_only: bool,
    /// Start of the returned window, in Unicode scalar values (chars) of the
    /// canonical conversation markdown. Default 0. Pass the previous page's
    /// `next_offset` to continue.
    #[serde(default)]
    pub offset: usize,
    /// Page size in Unicode scalar values. Default 20000; values above
    /// 1000000 are capped (`page_limit_reason: "envelope_cap"`). 0 is rejected.
    pub max_chars: Option<usize>,
    /// Conscious full-conversation fetch (up to 1000000 chars per response,
    /// then `has_more` with `next_offset`). Cannot be combined with `offset`,
    /// `max_chars` or `prefix_digest`.
    #[serde(default)]
    pub full: bool,
    /// Required whenever `offset > 0`: the `prefix_digest` returned with the
    /// previous page. A mismatch sets `prefix_changed` / `restart_required`
    /// and a warning to restart from offset 0.
    pub prefix_digest: Option<String>,
}

#[tool_router(router = session_tool_router, vis = "pub(super)")]
impl AicxMcpServer {
    #[tool(
        name = "aicx_session",
        description = "Open one session by id or unique prefix: metadata plus a paged conversation extract (`aicx sessions show` + `aicx extract <agent> --session … --conversation`). The extract is one canonical markdown paged by `offset`/`max_chars` (chars, default page 20000); continue with `next_offset` and the returned `prefix_digest` until `has_more` is false, or request `full: true` for a conscious full fetch. `message_map` gives per-message provenance and char spans without duplicating bodies. Ambiguous prefixes and missing ids fail closed with candidate counts. Does not attach or resume a provider session.",
        annotations(
            title = "AICX: open session",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn session_show(
        &self,
        Parameters(params): Parameters<SessionParams>,
    ) -> Result<CallToolResult, McpError> {
        let _request_activity = self.idle_memory.begin_request();
        tracing::info!(target: "mcp.audit", tool_name = "aicx_session", "mcp tool invoked");
        validate_string_len(Some(params.session.as_str()), 256, "session")?;
        validate_string_len(params.agent.as_deref(), 64, "agent")?;
        validate_string_len(params.prefix_digest.as_deref(), 64, "prefix_digest")?;
        let user_home = crate::source_path::discovery_home()
            .ok_or_else(|| McpError::internal_error("No operator home directory", None))?;
        let aicx_home = crate::aicx_home::resolve()
            .map_err(|e| McpError::internal_error(format!("AICX home error: {e}"), None))?;
        let payload = mcp_session::show_session(mcp_session::ShowSessionRequest {
            user_home: &user_home,
            aicx_home: &aicx_home,
            session: &params.session,
            agent: params.agent.as_deref(),
            conversation: params.conversation,
            user_only: params.user_only,
            offset: params.offset,
            max_chars: params.max_chars,
            full: params.full,
            prefix_digest: params.prefix_digest.as_deref(),
        })
        .map_err(mcp_session::SessionSurfaceError::into_mcp)?;
        let json = serde_json::to_string(&payload)
            .map_err(|e| McpError::internal_error(format!("Serialize session JSON: {e}"), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }
}
