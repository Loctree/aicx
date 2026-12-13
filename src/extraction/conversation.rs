#![allow(unused_imports)]
use super::*;

use super::projection::{
    ProjectionKind, ProjectionRole, ProjectionSpec, ResultBody, ShellExecutor,
};
use aicx_parser::engine::{
    AgentKind, ContextEpochRef, EntryOrigin, FrameClass, ProviderConversationRef, RefusalEvidence,
    RefusalReason, ScopeStatus, sha256_hex,
};

const EXACT_SHORT_DUP_MAX_CHARS: usize = 1000;
const EXACT_SHORT_DUP_WINDOW_MS: i64 = 2_000;

/// Label carried in `ConversationExtractStats.conversation_projection` once the
/// transcript is a view over [`ProjectionSpec`] (W2-T13) instead of the old
/// hard-coded `user_assistant_only` reducer.
pub const PROJECTION_LABEL: &str = "projection_spec";

/// Synthetic role of the lineage entries emitted by `--lineage` for the
/// walk itself (graph edges). Entries that came out of the model carry
/// `frame_class = LineageMeta` and need no synthetic role.
pub const LINEAGE_ROLE: &str = "lineage";

// ---------------------------------------------------------------------------
// Bridge: model -> throne vocabulary (single speech decision, W2-T13 / W2-R1)
// ---------------------------------------------------------------------------
//
// Since W2-R1 every throne-owned turn carries its `FrameClass` on
// `TimelineEntry::frame_class`; the projection kind is read from the class
// (`ProjectionKind::from_frame_class`) — `EchoSeal`, `LineageMeta` and
// `InterAgent` are distinguishable here without any local reducer. The
// role / `frame_kind` fallback below exists ONLY for entries that never went
// through the model (store chunks, importers, legacy archives, lanes the
// throne does not own: tool call/result, reasoning, harness events). This
// bridge stays the one place that turns a role / frame-kind string into a
// projection decision; consumers ask the spec, never compare role strings.

/// Speaker axis for a role string as the model emits it
/// (`output::report::role_str_for_turn`).
pub fn projection_role_for_role(role: &str) -> Option<ProjectionRole> {
    if role.eq_ignore_ascii_case("user") {
        Some(ProjectionRole::Human)
    } else if role.eq_ignore_ascii_case("assistant") || role.eq_ignore_ascii_case("model") {
        Some(ProjectionRole::Assistant)
    } else if role.eq_ignore_ascii_case("tool") {
        // Shell actions are the agent's actions: they follow the assistant
        // lane on the role axis and are dropped by `--user-only`.
        Some(ProjectionRole::Assistant)
    } else if role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case(LINEAGE_ROLE) {
        Some(ProjectionRole::System)
    } else {
        None
    }
}

/// Throne kind for a role string alone (entries without `frame_kind`).
pub fn projection_kind_for_role(role: &str) -> Option<ProjectionKind> {
    if role.eq_ignore_ascii_case(LINEAGE_ROLE) {
        Some(ProjectionKind::LineageMeta)
    } else if role.eq_ignore_ascii_case("user") {
        Some(ProjectionKind::Human)
    } else if role.eq_ignore_ascii_case("assistant") || role.eq_ignore_ascii_case("model") {
        Some(ProjectionKind::AssistantFinal)
    } else if role.eq_ignore_ascii_case("tool") {
        Some(ProjectionKind::ShellAction)
    } else if role.eq_ignore_ascii_case("system") {
        Some(ProjectionKind::Inject)
    } else {
        None
    }
}

/// Throne kind for one timeline entry: the carried `FrameClass` first
/// (W2-R1), then `frame_kind`, then role as the last fallback.
pub fn projection_kind_for_entry(entry: &TimelineEntry) -> Option<ProjectionKind> {
    if let Some(class) = &entry.frame_class {
        return Some(ProjectionKind::from_frame_class(class));
    }
    if entry.role.eq_ignore_ascii_case(LINEAGE_ROLE) {
        return Some(ProjectionKind::LineageMeta);
    }
    match entry.frame_kind {
        Some(FrameKind::UserMsg) => Some(ProjectionKind::Human),
        Some(FrameKind::AgentReply) => Some(ProjectionKind::AssistantFinal),
        Some(FrameKind::ToolCall) => Some(ProjectionKind::ShellAction),
        Some(FrameKind::InternalThought | FrameKind::SystemNote) => Some(ProjectionKind::Inject),
        None => projection_kind_for_role(&entry.role),
    }
}

/// Speaker axis for one timeline entry: the throne's `turn_role` when the
/// class is carried, the role string otherwise.
pub fn projection_role_for_entry(entry: &TimelineEntry) -> Option<ProjectionRole> {
    if let Some(class) = &entry.frame_class {
        return Some(match class.turn_role() {
            aicx_parser::engine::TurnRole::User => ProjectionRole::Human,
            aicx_parser::engine::TurnRole::Assistant | aicx_parser::engine::TurnRole::Tool => {
                ProjectionRole::Assistant
            }
            aicx_parser::engine::TurnRole::System => ProjectionRole::System,
        });
    }
    projection_role_for_role(&entry.role)
}

/// Human channel of an entry when the model carried it; `None` for
/// class-less entries (their channel is unknowable here, not `Direct`).
pub fn human_channel_for_entry(entry: &TimelineEntry) -> Option<aicx_parser::engine::HumanChannel> {
    entry
        .frame_class
        .as_ref()
        .and_then(FrameClass::human_channel)
}

/// Who ran this shell action, when the entry carries the class that proves it.
///
/// Adapters prove it from the transport: Codex `<user_shell_command>` is the
/// human's, a Claude `tool_use` with an `input.command` and a Codex
/// `exec` / `exec_command` / `shell` call are the agent's. `None` means
/// unprovable, not "agent": entries that never went through an adapter
/// (legacy archives, importers, store chunks) and tool calls that run no
/// command carry no executor. A narrowed executor axis withholds those rather
/// than guessing — see [`spec_admits_entry`].
pub fn shell_executor_for_entry(entry: &TimelineEntry) -> Option<ShellExecutor> {
    entry
        .frame_class
        .as_ref()
        .and_then(FrameClass::shell_executor)
}

/// `true` when the entry is the retained result *half* of a shell action —
/// the twin record adapters emit alongside the command.
///
/// The discriminator is the carried class, not the lane: `frame_kind` flattens
/// `TurnKind::ToolCall` and `TurnKind::ToolResult` onto one `FrameKind`, and
/// both halves speak with role `tool`. Adapters attach
/// [`FrameClass::ShellAction`] to the command and leave the result twin
/// class-less (codex `push_envelope`, junie `push_shell_action`; claude and
/// codex agent tool calls join the result into the class by call id), so
/// class absence is the precise signal.
///
/// Before this discriminator existed the predicate matched *both* halves and
/// `fold_shell_results` dropped the command with them: every shell action
/// vanished from codex and junie extracts, and `--result full` rendered
/// nothing at all.
pub fn is_shell_result_entry(entry: &TimelineEntry) -> bool {
    entry.frame_kind == Some(FrameKind::ToolCall)
        && entry.role.eq_ignore_ascii_case("tool")
        && entry.frame_class.is_none()
}

/// Does the spec emit this entry on both axes (role AND kind)?
///
/// Entries the bridge cannot classify (unknown role, no frame kind) are
/// withheld: an unclassifiable frame is not speech.
pub fn spec_admits_entry(spec: &ProjectionSpec, entry: &TimelineEntry) -> bool {
    let role_ok = projection_role_for_entry(entry).is_some_and(|role| spec.emits_role(role));
    let kind_ok = projection_kind_for_entry(entry).is_some_and(|kind| spec.emits_kind(kind));
    // Human channel (Decision 7): delayed speech (echo bus / queue) is a
    // channel the spec may withhold even when the kind is admitted.
    let channel_ok =
        human_channel_for_entry(entry).is_none_or(|channel| spec.emits_human_channel(channel));
    // Executor axis (Decision 5): only shell actions carry it. When the axis
    // is unnarrowed an unprovable executor is admitted; when the caller asked
    // for one executor specifically, an entry that cannot prove which one it
    // is stays out — showing an agent tool run under `--user-commands` would
    // be a lie, and guessing from the command text is exactly the heuristic
    // this axis replaces.
    let executor_ok = if kind_ok
        && projection_kind_for_entry(entry) == Some(ProjectionKind::ShellAction)
    {
        match shell_executor_for_entry(entry) {
            Some(executor) => spec.emits_shell_executor(executor),
            None => spec.shell_executors.len() == super::projection::all_shell_executors().len(),
        }
    } else {
        true
    };
    role_ok && kind_ok && channel_ok && executor_ok
}

/// Window axis (`-H` / `--since` / `--until`) evaluated against `now`.
/// Unbounded window admits everything; absence of a flag is never a silent
/// 30-day default.
pub fn entry_in_window(spec: &ProjectionSpec, entry: &TimelineEntry, now: DateTime<Utc>) -> bool {
    if spec.window.is_unbounded() {
        return true;
    }
    if let Some(hours) = spec.window.hours
        && hours > 0
        && entry.timestamp < now - Duration::hours(hours as i64)
    {
        return false;
    }
    if let Some(since) = spec.window.since.as_deref()
        && let Some(lower) = window_bound(since, false)
        && entry.timestamp < lower
    {
        return false;
    }
    if let Some(until) = spec.window.until.as_deref()
        && let Some(upper) = window_bound(until, true)
        && entry.timestamp > upper
    {
        return false;
    }
    true
}

fn window_bound(day: &str, end_of_day: bool) -> Option<DateTime<Utc>> {
    let date = NaiveDate::parse_from_str(day.trim(), "%Y-%m-%d").ok()?;
    let time = if end_of_day {
        NaiveTime::from_hms_opt(23, 59, 59)?
    } else {
        NaiveTime::MIN
    };
    Some(Utc.from_utc_datetime(&NaiveDateTime::new(date, time)))
}

/// Project axis (`-p` / `--project`): does this entry's working directory
/// belong to one of the requested projects?
///
/// Repeatable `-p` is an OR across projects; the result ANDs with every other
/// axis because [`apply_projection_at`] evaluates them together. Fail-closed
/// on purpose: with an active filter an entry whose cwd is unknown cannot be
/// *shown* to belong to the requested project, and the same rule already
/// governs session-level discovery (`session_matches_project_filter`).
pub fn entry_in_project(spec: &ProjectionSpec, entry: &TimelineEntry) -> bool {
    if spec.project.is_empty() {
        return true;
    }
    match entry.cwd.as_deref() {
        Some(cwd) => super::project_filter_matches_path(cwd, &spec.project),
        None => false,
    }
}

/// Retain only the entries the spec emits (role, kind, executor, project,
/// window), against one explicit `now`.
///
/// The cutoff is a parameter rather than a `Utc::now()` read inside the loop:
/// a bulk run projects hundreds of sessions, and re-reading the clock per
/// session would give each one a slightly different `-H` boundary. One command
/// = one cutoff.
pub fn apply_projection_at(
    entries: &mut Vec<TimelineEntry>,
    spec: &ProjectionSpec,
    now: DateTime<Utc>,
) {
    entries.retain(|entry| {
        spec_admits_entry(spec, entry)
            && entry_in_project(spec, entry)
            && entry_in_window(spec, entry, now)
    });
}

/// Retain only the entries the spec emits, reading the clock now. The vector
/// is a view being narrowed; the stored substrate is untouched
/// ([`super::projection::FLAGS_NEVER_MUTATE_THE_SUBSTRATE`]).
///
/// Prefer [`apply_projection_at`] when the caller already holds the
/// command-start cutoff.
pub fn apply_projection(entries: &mut Vec<TimelineEntry>, spec: &ProjectionSpec) {
    apply_projection_at(entries, spec, Utc::now());
}

/// Spec for the `--user-only` axis shared by extract and the MCP session
/// surface: roles narrowed to `Human`, everything else razor.
pub fn spec_for_user_only(user_only: bool) -> ProjectionSpec {
    let mut spec = ProjectionSpec::default();
    if user_only {
        spec.roles = vec![ProjectionRole::Human];
    }
    spec
}

/// Fold each shell action with its retained result into one entry whose
/// body is the spec's rendering (`$ cmd [N lines, sha256:…]`, head, or full).
///
/// The pair is `ToolCall` (command, role `assistant`) followed by
/// `ToolResult` (role `tool`) in the same session, as the adapters push them.
/// An orphan result (no command ahead of it) is dropped: it is not speech
/// and has no command marker to hang from. The hash is computed over the
/// retained text so `--result full` and the stub name the same body.
pub fn fold_shell_results(
    entries: Vec<TimelineEntry>,
    spec: &ProjectionSpec,
) -> Vec<TimelineEntry> {
    let mut folded: Vec<TimelineEntry> = Vec::with_capacity(entries.len());
    let mut iter = entries.into_iter().peekable();
    while let Some(mut entry) = iter.next() {
        if is_shell_result_entry(&entry) {
            continue;
        }
        if projection_kind_for_entry(&entry) == Some(ProjectionKind::ShellAction) {
            // Substrate first: when the class is carried it already holds both
            // halves (`cmd` + `Retained`), so the separate result record is a
            // twin of bytes we already have. Rendering from the class keeps
            // exactly one copy without comparing any text.
            if let Some(FrameClass::ShellAction { cmd, result, .. }) = entry.frame_class.clone() {
                // Consume an adjacent class-less twin so it is not re-emitted.
                if iter.peek().is_some_and(|next| {
                    is_shell_result_entry(next) && next.session_id == entry.session_id
                }) {
                    iter.next();
                }
                entry.message =
                    spec.project_shell_result(cmd.trim_end(), &result.text, &result.hash);
            } else {
                // Class-less lane (legacy archives, importers): the adjacent
                // record is the only evidence of the result body.
                let retained = match iter.peek() {
                    Some(next)
                        if is_shell_result_entry(next) && next.session_id == entry.session_id =>
                    {
                        iter.next().map(|next| next.message)
                    }
                    _ => None,
                };
                let retained_text = retained.as_deref().unwrap_or("");
                let hash = sha256_hex(retained_text.as_bytes());
                entry.message =
                    spec.project_shell_result(entry.message.trim_end(), retained_text, &hash);
            }
        }
        folded.push(entry);
    }
    folded
}

/// Parse the `--result` grammar: `none` | `head=N` | `full`.
pub fn parse_result_body_token(token: &str) -> Result<ResultBody, String> {
    let token = token.trim();
    match token {
        "none" | "" => Ok(ResultBody::None),
        "full" => Ok(ResultBody::Full),
        _ => match token.strip_prefix("head=") {
            Some(n) => n
                .parse::<usize>()
                .map(ResultBody::Head)
                .map_err(|_| format!("--result head=N needs a non-negative integer, got `{n}`")),
            None => Err(format!(
                "--result accepts none | head=N | full, got `{token}`"
            )),
        },
    }
}

/// Parse the `--kind` tokens into throne kinds; the first unknown token is
/// returned as the error so the CLI can refuse loudly instead of silently
/// widening or narrowing the view.
pub fn parse_kind_tokens(tokens: &[String]) -> Result<Vec<ProjectionKind>, String> {
    let mut kinds = Vec::with_capacity(tokens.len());
    for token in tokens {
        for piece in token.split(',') {
            let piece = piece.trim();
            if piece.is_empty() {
                continue;
            }
            match ProjectionKind::from_cli_token(piece) {
                Some(kind) => {
                    if !kinds.contains(&kind) {
                        kinds.push(kind);
                    }
                }
                None => {
                    return Err(format!(
                        "--kind `{piece}` is not a throne kind (human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent)"
                    ));
                }
            }
        }
    }
    Ok(kinds)
}

/// Roles a set of throne kinds speaks with. `--kind` names lanes, and a lane
/// carries its speaker: asking for `inter_agent` (system lane) while the
/// role axis still says "human + assistant" would admit nothing. The role
/// axis therefore follows the kinds; `--user-only` narrows it afterwards.
/// The role / kind / executor flags of one extract invocation, before they
/// become a [`ProjectionSpec`].
///
/// One struct for `aicx extract <agent>` and `aicx extract all` so the two
/// surfaces cannot drift into different meanings for the same word.
#[derive(Debug, Default, Clone)]
pub struct AxisFlags {
    pub user_only: bool,
    pub agent_only: bool,
    pub user_commands: bool,
    pub agent_commands: bool,
    pub kinds: Vec<String>,
    /// `--conversation`: the denoised speech view. It has no shell lane (see
    /// [`project_conversation`]), so the resolver can refuse a command filter
    /// here instead of returning an empty transcript.
    pub conversation: bool,
}

/// A flag combination that can only ever produce an empty projection.
///
/// Emitted instead of returning zero entries: a silent empty result is
/// indistinguishable from "this session really had nothing", and the operator
/// cannot tell which one they got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxisConflict {
    pub code: &'static str,
    pub message: String,
    pub fix: &'static str,
}

impl AxisConflict {
    fn new(code: &'static str, message: impl Into<String>, fix: &'static str) -> Self {
        Self {
            code,
            message: message.into(),
            fix,
        }
    }
}

/// Fold the role / kind / command flags onto a spec.
///
/// Rules, in the order they are applied:
/// 1. `--kind` (when given) is the explicit kind set and implies its roles.
/// 2. `--user-commands` / `--agent-commands` select the `shell_action` lane
///    and narrow its executor axis. Passing both means both executors, not a
///    conflict — an operator asking for every command is asking one question.
/// 3. `--user-only` / `--agent-only` narrow the speaker axis.
/// 4. A command flag combined with a speaker-only flag is a contradiction:
///    shell actions render on the assistant lane, `--user-only` keeps only the
///    human lane, and `--agent-only` keeps only assistant *speech*. Each of
///    those intersections is provably empty, so it is refused loudly.
pub fn apply_axis_flags(spec: &mut ProjectionSpec, flags: &AxisFlags) -> Result<(), AxisConflict> {
    let wants_commands = flags.user_commands || flags.agent_commands;

    if flags.user_only && flags.agent_only {
        return Err(AxisConflict::new(
            "conflicting_role_filters",
            "--user-only and --agent-only select disjoint speakers; nothing can satisfy both",
            "pick one speaker axis, or drop both to keep the razor default",
        ));
    }
    if wants_commands && (flags.user_only || flags.agent_only) {
        let role_flag = if flags.user_only {
            "--user-only"
        } else {
            "--agent-only"
        };
        return Err(AxisConflict::new(
            "conflicting_role_and_command_filters",
            format!(
                "{role_flag} selects speech only, while --user-commands/--agent-commands select the shell_action lane; the intersection is always empty"
            ),
            "drop the speaker flag, or ask for both lanes with `--kind human,shell_action`",
        ));
    }

    if flags.conversation && wants_commands {
        return Err(AxisConflict::new(
            "conflicting_conversation_and_command_filters",
            "--conversation is the denoised speech view and carries no shell_action lane, so it cannot be combined with --user-commands/--agent-commands",
            "drop --conversation to get the command lane, or drop the command flag",
        ));
    }

    if !flags.kinds.is_empty() {
        spec.kinds = parse_kind_tokens(&flags.kinds).map_err(|reason| {
            AxisConflict::new(
                "invalid_kind_token",
                reason,
                "pass throne kinds: human, echo_seal, shell_action, inject, assistant_final, lineage_meta, inter_agent",
            )
        })?;
        spec.roles = roles_for_kinds(&spec.kinds);
    }

    if wants_commands {
        if !flags.kinds.is_empty() && !spec.kinds.contains(&ProjectionKind::ShellAction) {
            return Err(AxisConflict::new(
                "conflicting_kind_and_command_filters",
                "--user-commands/--agent-commands need the shell_action lane, which the given --kind excludes",
                "add shell_action to --kind, or drop the command flag",
            ));
        }
        if flags.kinds.is_empty() {
            spec.kinds = vec![ProjectionKind::ShellAction];
            spec.roles = roles_for_kinds(&spec.kinds);
        }
        spec.shell_executors = match (flags.user_commands, flags.agent_commands) {
            (true, true) => super::projection::all_shell_executors(),
            (true, false) => vec![ShellExecutor::Human],
            (false, true) => vec![ShellExecutor::Agent],
            (false, false) => unreachable!("wants_commands implies one of the two"),
        };
    }

    if flags.user_only {
        spec.roles.retain(|role| *role == ProjectionRole::Human);
        if spec.roles.is_empty() {
            return Err(AxisConflict::new(
                "conflicting_role_and_kind_filters",
                "--user-only keeps the human lane, which the given --kind excludes",
                "add human (or echo_seal) to --kind, or drop --user-only",
            ));
        }
    }
    if flags.agent_only {
        // Assistant speech, deliberately narrow: reasoning (`inject`),
        // inter-agent traffic and lineage metadata are not the assistant
        // talking to the operator and must not be dressed up as if they were.
        spec.roles.retain(|role| *role == ProjectionRole::Assistant);
        spec.kinds
            .retain(|kind| *kind == ProjectionKind::AssistantFinal);
        if spec.kinds.is_empty() {
            return Err(AxisConflict::new(
                "conflicting_role_and_kind_filters",
                "--agent-only keeps assistant_final, which the given --kind excludes",
                "add assistant_final to --kind, or drop --agent-only",
            ));
        }
    }
    Ok(())
}

pub fn roles_for_kinds(kinds: &[ProjectionKind]) -> Vec<ProjectionRole> {
    let mut roles = Vec::with_capacity(3);
    for kind in kinds {
        let role = match kind {
            ProjectionKind::Human | ProjectionKind::EchoSeal => ProjectionRole::Human,
            ProjectionKind::AssistantFinal | ProjectionKind::ShellAction => {
                ProjectionRole::Assistant
            }
            ProjectionKind::Inject | ProjectionKind::LineageMeta | ProjectionKind::InterAgent => {
                ProjectionRole::System
            }
        };
        if !roles.contains(&role) {
            roles.push(role);
        }
    }
    roles
}

// ---------------------------------------------------------------------------
// Lineage: a graph of tagged conversation refs, not a list of ids (W2-R1)
// ---------------------------------------------------------------------------

/// How a child conversation is attached to its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineageEdgeKind {
    /// Provider wrote the pointer down (Codex `forked_from_id`).
    DeclaredFork,
    /// Sub-agent thread under a parent thread (Codex `parent_thread_id`).
    ParentThread,
    /// Established by identical records in both files (Claude `/fork`
    /// copies the origin's prefix with the same `uuid`s; no pointer exists).
    SharedPrefix,
}

impl LineageEdgeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DeclaredFork => "declared_fork",
            Self::ParentThread => "parent_thread",
            Self::SharedPrefix => "shared_prefix",
        }
    }
}

/// One conversation in the lineage graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageNode {
    /// Hops from the requested conversation (0 = the request itself).
    pub depth: usize,
    /// Provider-tagged identity — Codex nodes carry `tree_session_id` /
    /// `thread_id` / `parent_thread_id`, Claude nodes `session_id`.
    pub conversation: ProviderConversationRef,
    /// `false` when a parent is named but the catalog could not locate it.
    pub resolved: bool,
    /// Entries native to this node in the merged timeline.
    pub own_entries: usize,
    /// Entries this node shares with a parent (counted once, tagged
    /// `EntryOrigin::InheritedFrom`).
    pub inherited_entries: usize,
    /// Compaction boundaries of this node: context epochs, never sources.
    pub epochs: Vec<ContextEpochRef>,
}

impl LineageNode {
    pub fn node_id(&self) -> &str {
        self.conversation.node_id()
    }
}

/// One parent pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageEdge {
    pub child: String,
    pub parent: String,
    pub kind: LineageEdgeKind,
    pub resolved: bool,
}

/// The lineage of one requested conversation: nodes keyed by
/// `ProviderConversationRef::node_id`, edges child → parent, and the
/// branch boundary of each node (where its own history starts in the
/// merged timeline). Inherited history is stored once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LineageGraph {
    pub root: String,
    pub nodes: Vec<LineageNode>,
    pub edges: Vec<LineageEdge>,
}

impl LineageGraph {
    pub fn new(root: ProviderConversationRef, epochs: Vec<ContextEpochRef>) -> Self {
        let root_id = root.node_id().to_owned();
        Self {
            root: root_id,
            nodes: vec![LineageNode {
                depth: 0,
                conversation: root,
                resolved: true,
                own_entries: 0,
                inherited_entries: 0,
                epochs,
            }],
            edges: Vec::new(),
        }
    }

    pub fn node(&self, id: &str) -> Option<&LineageNode> {
        self.nodes.iter().find(|node| node.node_id() == id)
    }

    pub fn node_mut(&mut self, id: &str) -> Option<&mut LineageNode> {
        self.nodes.iter_mut().find(|node| node.node_id() == id)
    }

    /// Attach `parent` under `child`. Returns `false` (and adds nothing)
    /// when the parent is already in the graph — a cycle or a diamond is
    /// reported by the caller, not silently walked twice.
    pub fn attach_parent(
        &mut self,
        child: &str,
        parent: ProviderConversationRef,
        kind: LineageEdgeKind,
        resolved: bool,
        epochs: Vec<ContextEpochRef>,
    ) -> bool {
        let parent_id = parent.node_id().to_owned();
        if self.node(&parent_id).is_some() {
            return false;
        }
        let depth = self.node(child).map_or(0, |node| node.depth) + 1;
        self.nodes.push(LineageNode {
            depth,
            conversation: parent,
            resolved,
            own_entries: 0,
            inherited_entries: 0,
            epochs,
        });
        self.edges.push(LineageEdge {
            child: child.to_owned(),
            parent: parent_id,
            kind,
            resolved,
        });
        true
    }

    /// Record an unresolved parent pointer (named in the meta, absent from
    /// the catalog) as a dangling node so the report says so.
    pub fn attach_unresolved(&mut self, child: &str, parent_id: &str, kind: LineageEdgeKind) {
        let agent = self
            .node(child)
            .map_or(AgentKind::Codex, |node| node.conversation.agent());
        let parent = ProviderConversationRef::from_store_id(agent, parent_id);
        self.attach_parent(child, parent, kind, false, Vec::new());
    }

    /// The node that owns no parent edge.
    pub fn is_root_only(&self) -> bool {
        self.edges.is_empty()
    }

    /// One line per node/edge, in walk order: what the graph knows.
    pub fn render_lines(&self) -> Vec<String> {
        let mut lines = Vec::with_capacity(self.nodes.len() + self.edges.len());
        for node in &self.nodes {
            let id = node.node_id();
            let parents: Vec<&LineageEdge> =
                self.edges.iter().filter(|edge| edge.child == id).collect();
            if parents.is_empty() {
                let unobserved = node.conversation.unobserved();
                let note = if unobserved.is_empty() {
                    String::new()
                } else {
                    format!(" (unobserved: {})", unobserved.join(","))
                };
                lines.push(format!(
                    "lineage[{}]: {} {} (root; no parent pointer){note}",
                    node.depth,
                    node.conversation.agent().as_str(),
                    id
                ));
            }
            for edge in parents {
                lines.push(format!(
                    "lineage[{}]: {} {} <- {} via {}{}",
                    node.depth,
                    node.conversation.agent().as_str(),
                    id,
                    edge.parent,
                    edge.kind.as_str(),
                    if edge.resolved {
                        ""
                    } else {
                        " (parent not in session catalog)"
                    }
                ));
            }
            for epoch in &node.epochs {
                lines.push(format!(
                    "lineage[{}]: {} epoch #{} (compaction; {} replaced ref(s); not a source)",
                    node.depth,
                    id,
                    epoch.compaction_index,
                    epoch.replacement_refs.len()
                ));
            }
            if node.inherited_entries > 0 {
                lines.push(format!(
                    "lineage[{}]: {} shares {} entrie(s) with its parent (counted once)",
                    node.depth, id, node.inherited_entries
                ));
            }
        }
        lines
    }
}

/// Materialize the lineage graph as timeline entries the projection can emit
/// under `ProjectionKind::LineageMeta`. Timestamps come from the child's
/// first entry so the lines sort ahead of the history they annotate.
pub fn lineage_entries(
    agent: &str,
    graph: &LineageGraph,
    anchor: DateTime<Utc>,
) -> Vec<TimelineEntry> {
    graph
        .render_lines()
        .into_iter()
        .map(|line| TimelineEntry {
            timestamp: anchor,
            agent: agent.to_string(),
            session_id: graph.root.clone(),
            role: LINEAGE_ROLE.to_string(),
            message: line,
            frame_class: None,
            lineage_origin: Some(EntryOrigin::Own),
            frame_kind: Some(FrameKind::SystemNote),
            branch: None,
            cwd: None,
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: Some("lineage_walk".to_string()),
            source_path: None,
            source_sha256: None,
            source_line_span: None,
        })
        .collect()
}

/// Result of laying a parent's timeline under a child's.
#[derive(Debug, Clone)]
pub struct InheritedMerge {
    pub entries: Vec<TimelineEntry>,
    /// Child entries that also exist in the parent: kept once, tagged
    /// `EntryOrigin::InheritedFrom`.
    pub inherited_from_parent: usize,
    /// Parent entries beyond the branch point: the parent's own
    /// continuation, tagged `EntryOrigin::ParentOnly`.
    pub parent_only: usize,
}

fn record_key(entry: &TimelineEntry) -> (i64, String, String) {
    (
        entry.timestamp.timestamp_millis(),
        entry.role.to_ascii_lowercase(),
        entry.message.trim().to_owned(),
    )
}

/// Lay `parent` under `child` without doubling the history the child
/// inherited. A record present in both (same seal timestamp, role and body
/// — the Claude fork prefix is a byte copy with identical `uuid`s, so this
/// is exact, not fuzzy) stays once, on the child, tagged
/// `InheritedFrom { conversation: parent, via }`. Parent records the child
/// does not carry are the parent's own branch and are tagged `ParentOnly`.
/// Nothing is dropped and nothing is emitted twice.
pub fn merge_inherited(
    child: Vec<TimelineEntry>,
    parent: Vec<TimelineEntry>,
    parent_ref: &ProviderConversationRef,
    via: LineageEdgeKind,
) -> InheritedMerge {
    let mut parent_keys: HashMap<(i64, String, String), usize> = HashMap::new();
    for entry in &parent {
        *parent_keys.entry(record_key(entry)).or_insert(0) += 1;
    }
    let mut inherited_from_parent = 0usize;
    let mut entries: Vec<TimelineEntry> = Vec::with_capacity(child.len() + parent.len());
    for mut entry in child {
        let key = record_key(&entry);
        if let Some(remaining) = parent_keys.get_mut(&key)
            && *remaining > 0
        {
            *remaining -= 1;
            inherited_from_parent += 1;
            entry.lineage_origin = Some(EntryOrigin::InheritedFrom {
                conversation: parent_ref.clone(),
                via: via.as_str().to_owned(),
            });
        } else if entry.lineage_origin.is_none() {
            entry.lineage_origin = Some(EntryOrigin::Own);
        }
        entries.push(entry);
    }
    let mut parent_only = 0usize;
    for mut entry in parent {
        let key = record_key(&entry);
        // Keys still counted here were never matched by a child record.
        if let Some(remaining) = parent_keys.get_mut(&key)
            && *remaining > 0
        {
            *remaining -= 1;
            parent_only += 1;
            entry.lineage_origin = Some(EntryOrigin::ParentOnly {
                conversation: parent_ref.clone(),
            });
            entries.push(entry);
        }
    }
    entries.sort_by_key(|entry| entry.timestamp);
    InheritedMerge {
        entries,
        inherited_from_parent,
        parent_only,
    }
}

// ---------------------------------------------------------------------------
// Scope: is this span one workstream? (W2-R1)
// ---------------------------------------------------------------------------

/// Structural scope of a span of entries, with the evidence that produced it.
///
/// Serializable so the overlay conversation cache can keep a session's report
/// next to its signal frames: the report is judged before the signal
/// projection and cannot be rebuilt from the frames it leaves.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScopeReport {
    pub status: ScopeStatus,
    pub cwds: Vec<String>,
    pub branches: Vec<String>,
    pub entries: usize,
    /// Entries whose turn-window workdir evidence conflicted (more than one
    /// repo identity). Any conflict makes the span a mixed candidate on its
    /// own — unknown scope never inherits a project bucket by silence.
    pub conflicts: usize,
    /// Distinct cwds that existed in the session but were removed before this
    /// report was built, because `.aicxignore` hides those repositories.
    ///
    /// The COUNT is kept and the path deliberately is not: a hidden repository
    /// must not be re-published through the scope surface, but a session whose
    /// baseline was hidden must not look homogeneous either — that is how a
    /// foreign cwd plus cwd-less frames would inherit the cataloged project.
    pub hidden_scopes: usize,
}

impl ScopeReport {
    /// Does this session actually span more than one scope?
    ///
    /// `status` alone cannot answer that: `ScopeStatus::MixedCandidate` is
    /// also how an ordinary branch switch inside ONE unchanged checkout is
    /// recorded. Whole-session attribution stays valid there — only a proven
    /// workdir conflict or more than one observed repository makes a session
    /// unservable as one bucket.
    pub fn scope_mixed(&self) -> bool {
        // A hidden scope is evidence of another checkout, not absence of it.
        // `.aicxignore` can remove a session's ONLY cwd-bearing frames, and
        // what remains then looks homogeneous while we positively know it is
        // not — so one hidden scope is already mixed, with or without a second
        // visible one.
        self.conflicts > 0 || self.hidden_scopes > 0 || self.observed_repositories() > 1
    }

    /// How many repositories the observed cwds name.
    ///
    /// Two spellings inside one checkout — `/repo` and `/repo/pkg` after a
    /// `cd` — are one repository; a nested checkout or submodule is its own.
    /// Counting raw strings called every such session mixed, and its cwd-less
    /// frames were then dropped from project results.
    ///
    /// This is an identity count, not a membership test, so it fails OPEN
    /// the way the turn-window reduction does: a path that no longer exists —
    /// a deleted `target/tmp-build`, a removed worktree — is not evidence of
    /// a second repository while a checkout that plausibly contains it was
    /// observed. Where nothing resolves on this host, lexical containment
    /// decides, so two unrelated historical paths still count twice.
    fn observed_repositories(&self) -> usize {
        aicx_parser::engine::repository_count(self.cwds.iter().map(String::as_str))
    }

    /// Does this session hold anything the cataloged checkout cannot claim?
    ///
    /// [`Self::scope_mixed`] answers "more than one scope", which a session
    /// re-scoped wholesale to ONE foreign checkout passes: one cwd, no
    /// conflict, internally perfectly consistent — and every frame of it
    /// belongs to another repository. Whole-session attribution is only safe
    /// when the observed scope is also the cataloged one.
    pub fn scope_foreign_to(&self, baseline: Option<&str>) -> bool {
        if self.scope_mixed() {
            return true;
        }
        match baseline.map(str::trim).filter(|base| !base.is_empty()) {
            Some(base) => self
                .cwds
                .iter()
                .any(|cwd| !aicx_parser::engine::workdir_within_scope(cwd, base)),
            // No cataloged checkout at all, but frames that name one. There
            // is nothing to prove membership AGAINST, and "cannot prove" is
            // not "belongs here": serving the session whole would stamp every
            // frame with the catalog row's project on no evidence, while the
            // per-frame census lane rejects exactly those cwds because it
            // cannot prove them either. The two lanes have to agree.
            None => !self.cwds.is_empty(),
        }
    }
}

/// Scope from the entries' own `cwd` / `branch` evidence. Unknown values do
/// not count as a second workstream; topic-level mixing inside one cwd is
/// invisible here and is not guessed at.
pub fn scope_report_for_entries(entries: &[TimelineEntry]) -> ScopeReport {
    let cwds: BTreeSet<String> = entries
        .iter()
        .filter_map(|entry| entry.cwd.as_deref())
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_owned)
        .collect();
    let branches: BTreeSet<String> = entries
        .iter()
        .filter_map(|entry| entry.branch.as_deref())
        .map(str::trim)
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned)
        .collect();
    let conflicts = entries.iter().filter(|entry| entry.scope_conflict).count();
    // `scope_unattributed` is deliberately NOT folded into this status, unlike
    // `ScopeStatus::join` on the parser model. There `Unattributed` outranks
    // `MixedCandidate` because the model's consumer decides bucket
    // inheritance per span. Here that decision is made per FRAME — the
    // project filter drops every unattributed frame in both lanes before
    // anything is served — and this status is the MIXING signal: records of
    // a `MixedCandidate` session carry a `scope_status=mixed_candidate`
    // evidence line. Letting one unplaceable window overwrite it would erase
    // that line from a session that is braided as well.
    let status = if conflicts > 0 {
        ScopeStatus::MixedCandidate
    } else {
        ScopeStatus::from_evidence(
            cwds.iter().map(String::as_str),
            branches.iter().map(String::as_str),
        )
    };
    ScopeReport {
        hidden_scopes: 0,
        status,
        cwds: cwds.into_iter().collect(),
        branches: branches.into_iter().collect(),
        entries: entries.len(),
        conflicts,
    }
}

/// The refusal a single-history distiller (`continuity`) must return for a
/// mixed candidate instead of `Ok(empty)` or a braided narrative. `None`
/// when the scope is not mixed or the caller explicitly asked to distill
/// mixed spans.
pub fn refuse_mixed_workstream(
    agent: AgentKind,
    session_id: &str,
    report: &ScopeReport,
    distill_mixed: bool,
) -> Option<RefusalReason> {
    // The report's own scope predicate, not the generic status. `status` is
    // `MixedCandidate` for an ordinary branch switch inside ONE unchanged
    // checkout — refusing those is how homogeneous sessions lost their
    // history — and it stays quiet when `.aicxignore` hid a whole scope,
    // which is exactly when refusing is right.
    if distill_mixed || !report.scope_mixed() {
        return None;
    }
    let mut consumed_by_kind = std::collections::BTreeMap::new();
    consumed_by_kind.insert("timeline_entry".to_owned(), report.entries as u64);
    let mut examined = Vec::with_capacity(report.cwds.len() + report.branches.len() + 1);
    examined.push(format!(
        "scope_status={} cwds={} branches={}",
        report.status.as_str(),
        report.cwds.len(),
        report.branches.len()
    ));
    examined.extend(report.cwds.iter().map(|cwd| format!("cwd={cwd}")));
    examined.extend(
        report
            .branches
            .iter()
            .map(|branch| format!("branch={branch}")),
    );
    Some(RefusalReason::MixedWorkstream {
        agent,
        session_id: session_id.to_owned(),
        cwds: report.cwds.clone(),
        branches: report.branches.clone(),
        evidence: RefusalEvidence {
            raw_unit_count: report.entries as u64,
            consumed_by_kind,
            known_skipped: std::collections::BTreeMap::new(),
            threshold: 1,
            found: report.cwds.len().max(report.branches.len()) as u64,
            examined,
        },
    })
}

#[derive(Debug, Clone)]
pub struct ConversationProjection {
    pub messages: Vec<ConversationMessage>,
    pub exact_short_duplicates_dropped: usize,
    /// Count of harness-injected synthetic user turns removed from the
    /// projection (slash-command / skill bodies, inline `! command` local
    /// execution I/O, and system/hook reminders). See
    /// [`is_harness_injected_noise`].
    pub harness_noise_dropped: usize,
    /// Count of class-proven tool actions (`FrameClass::ShellAction`) kept out
    /// of the speech view. Transparency counter only: the filter decision is
    /// unchanged and the actions remain available via `--kind shell_action`.
    pub shell_actions_dropped: usize,
}

/// Head-anchored markers that identify a synthetic, harness-injected user turn
/// rather than real conversation. Detection requires the marker to sit at the
/// very head of the raw message body (see [`is_harness_injected_noise`]).
///
/// All entries are matched as a literal prefix on the left-trimmed message.
/// Most are `<…>` wrapper tags; `Base directory for this skill:` is the prose
/// preamble the harness prepends when it injects a loaded skill body as its own
/// user turn (the skill invocation `<command-name>` wrapper and the skill body
/// can arrive as separate messages).
const HARNESS_HEAD_MARKERS: [&str; 8] = [
    "<command-message>",      // slash-command / skill invocation (+ injected body)
    "<command-name>",         // slash-command / skill invocation name
    "<local-command-caveat>", // inline `! command` execution caveat
    "<bash-input>",           // inline `! command` input echo
    "<bash-stdout>",          // inline `! command` captured stdout/stderr turn
    "<bash-stderr>",          //
    "<system-reminder>",      // system / hook injected reminder
    "Base directory for this skill:", // injected skill body preamble
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntentLineModality {
    TypedDirective,
    PastedReference,
    Other,
}

const PASTED_REFERENCE_HEAD_MARKERS: [&str; 2] = [
    ">",              // Markdown blockquote pasted as reference material
    "[Pasted text #", // Claude clipboard placeholder for pasted content
];

const TYPED_DIRECTIVE_HEAD_MARKERS: [&str; 4] = [
    "zadanie:", // Polish "Task:" directive head
    "task:", "intent:", "[intent]",
];

/// Classify whether a user-authored line is a typed directive or pasted
/// reference material.
///
/// Like [`is_harness_injected_noise`], detection is role-disciplined and
/// head-anchored on the raw left-trimmed line. Markers that appear deeper in a
/// line are ordinary quoted content and do not change the modality.
pub(crate) fn intent_line_modality(role: &str, line: &str) -> IntentLineModality {
    if projection_role_for_role(role) != Some(ProjectionRole::Human) {
        return IntentLineModality::Other;
    }

    let head = line.trim_start();
    if PASTED_REFERENCE_HEAD_MARKERS
        .iter()
        .any(|marker| head.starts_with(marker))
    {
        return IntentLineModality::PastedReference;
    }

    // Allocation-free case-insensitive prefix check: this runs for every
    // transcript line, and the markers are ASCII.
    if TYPED_DIRECTIVE_HEAD_MARKERS.iter().any(|marker| {
        head.get(..marker.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(marker))
    }) {
        return IntentLineModality::TypedDirective;
    }

    IntentLineModality::Other
}

/// True when `message` is a harness-injected synthetic user turn rather than
/// real conversation: a slash-command / skill invocation (with its injected
/// skill body), inline `! command` local execution I/O, or a system/hook
/// reminder.
///
/// Detection is intentionally **head-anchored on the raw message** and limited
/// to the `user` role. This keeps two carve-outs honest:
///   * **Pasted transcripts** that merely *contain* these markers deeper in
///     the body (e.g. a user pasting a prior session log) are preserved — the
///     markers are not at the head, so the turn is treated as real input.
///   * **Assistant-authored content** (skill-creation bodies, hook-development
///     output) is never matched, because only user-role turns are considered.
///
/// Guardian/approval-assessor sessions are deliberately NOT filtered here:
/// their wrapper prompts and verdicts are meaningful control-plane evidence,
/// preserved in full for conversations, extract and forensic search. They are
/// excluded only from the project-intent stream — see the `session_kind`
/// check in the intents collection lanes.
pub fn is_harness_injected_noise(role: &str, message: &str) -> bool {
    if projection_role_for_role(role) != Some(ProjectionRole::Human) {
        return false;
    }
    let head = message.trim_start();
    HARNESS_HEAD_MARKERS
        .iter()
        .any(|marker| head.starts_with(marker))
}

/// Project timeline entries into a denoised conversation stream.
///
/// Filters to only `user` and `assistant` roles, resolves repo/project identity
/// from `cwd` + project filter, and preserves provenance fields.
pub fn to_conversation(
    entries: &[TimelineEntry],
    project_filter: &[String],
) -> Vec<ConversationMessage> {
    to_conversation_with_stats(entries, project_filter).messages
}

pub fn to_conversation_with_stats(
    entries: &[TimelineEntry],
    project_filter: &[String],
) -> ConversationProjection {
    project_conversation(entries, project_filter, &ProjectionSpec::default())
}

/// Project timeline entries through one [`ProjectionSpec`] (W2-T13).
///
/// The spec is the only speech decision: which roles, which throne kinds,
/// which window, how a retained shell result renders, whether dialogue is
/// truncated. What remains here is transcript denoising that is not a role
/// decision — harness-injected turns and the 2 s exact-short-duplicate drop —
/// plus assembling the shell action (`$ cmd`) with its retained result into a
/// single rendered message.
pub fn project_conversation(
    entries: &[TimelineEntry],
    project_filter: &[String],
    spec: &ProjectionSpec,
) -> ConversationProjection {
    let now = Utc::now();
    let mut harness_noise_dropped = 0usize;
    let mut shell_actions_dropped = 0usize;
    let mut messages: Vec<ConversationMessage> = Vec::with_capacity(entries.len());
    for entry in fold_shell_results(entries.to_vec(), spec) {
        let entry = &entry;
        if !entry_in_window(spec, entry, now) {
            continue;
        }
        let Some(kind) = projection_kind_for_entry(entry) else {
            continue;
        };
        // The conversation view renders every kept entry under a speaker
        // heading (`assistant:` for the tool lane). A tool run printed under
        // that heading claims the assistant *said* it, which is a lie the
        // substrate can disprove: an entry carrying `FrameClass::ShellAction`
        // is a proven tool action and stays out of the speech view.
        //
        // Class-less shell stubs are a different case. Nothing proves what
        // they are, the legacy lane has always shown them, and withholding
        // them would drop material on a guess — so they stay (razor:
        // "human speech + final answers + shell stubs"). Either way the
        // action itself is never lost: the report view and
        // `--kind shell_action` render it from the substrate.
        if kind == ProjectionKind::ShellAction && entry.frame_class.is_some() {
            shell_actions_dropped += 1;
            continue;
        }
        if !spec_admits_entry(spec, entry) {
            continue;
        }
        let mut rendered = entry.message.clone();
        // Drop harness-injected synthetic user turns (slash-command / skill
        // bodies, inline `! command` I/O, system/hook reminders). Real
        // conversation — including pasted transcripts and assistant-authored
        // skill/hook content — is preserved. See `is_harness_injected_noise`.
        if is_harness_injected_noise(&entry.role, &entry.message) {
            harness_noise_dropped += 1;
            continue;
        }
        if matches!(
            kind,
            ProjectionKind::Human | ProjectionKind::EchoSeal | ProjectionKind::AssistantFinal
        ) {
            rendered = spec.project_message_body(&rendered);
        }
        let (message_kind, collapse_stub_kind) = classify_conversation_message(&entry.message);
        messages.push(ConversationMessage {
            timestamp: entry.timestamp,
            agent: entry.agent.clone(),
            session_id: entry.session_id.clone(),
            role: entry.role.clone(),
            message: rendered,
            repo_project: repo_name_from_cwd(entry.cwd.as_deref(), project_filter),
            source_path: entry.cwd.clone(),
            branch: entry.branch.clone(),
            message_kind,
            collapse_stub_kind,
        });
    }

    let mut projection = drop_exact_short_user_duplicates(messages);
    projection.harness_noise_dropped = harness_noise_dropped;
    projection.shell_actions_dropped = shell_actions_dropped;
    projection
}

/// Compute a stable 64-bit key for `(agent, session_id, trimmed message)`
/// without allocating new `String`s on the hot dedup path. Uses SipHash-1-3
/// with null-byte delimiters between the fields to avoid prefix collisions
/// between e.g. `("a", "bc", "d")` and `("ab", "c", "d")`.
///
/// `agent` is part of the key because imported streams can emit a shared
/// fallback session id when their source lacks one. Without the agent in the
/// key, identical short
/// prompts from two unrelated agent streams within a 2 s window would be
/// silently merged.
fn exact_short_dup_key(agent: &str, session_id: &str, trimmed: &str) -> u64 {
    use siphasher::sip::SipHasher13;
    use std::hash::{Hash, Hasher};
    let mut hasher = SipHasher13::new();
    agent.hash(&mut hasher);
    0u8.hash(&mut hasher);
    session_id.hash(&mut hasher);
    0u8.hash(&mut hasher);
    trimmed.hash(&mut hasher);
    hasher.finish()
}

fn drop_exact_short_user_duplicates(messages: Vec<ConversationMessage>) -> ConversationProjection {
    let mut deduped: Vec<ConversationMessage> = Vec::with_capacity(messages.len());
    let mut last_seen_user: HashMap<u64, DateTime<Utc>> = HashMap::new();
    let mut exact_short_duplicates_dropped = 0;

    for msg in messages {
        let trimmed = msg.message.trim();
        let is_short_user = projection_role_for_role(&msg.role) == Some(ProjectionRole::Human)
            && trimmed.len() <= EXACT_SHORT_DUP_MAX_CHARS;
        let is_exact_short_duplicate = if is_short_user {
            let key = exact_short_dup_key(&msg.agent, &msg.session_id, trimmed);
            let is_duplicate = last_seen_user.get(&key).is_some_and(|previous_timestamp| {
                msg.timestamp
                    .signed_duration_since(*previous_timestamp)
                    .num_milliseconds()
                    .abs()
                    <= EXACT_SHORT_DUP_WINDOW_MS
            });

            last_seen_user.insert(key, msg.timestamp);
            is_duplicate
        } else {
            false
        };

        if !is_exact_short_duplicate {
            deduped.push(msg);
        } else {
            exact_short_duplicates_dropped += 1;
        }
    }

    ConversationProjection {
        messages: deduped,
        exact_short_duplicates_dropped,
        harness_noise_dropped: 0,
        shell_actions_dropped: 0,
    }
}

fn classify_conversation_message(message: &str) -> (MessageKind, Option<CollapseStubKind>) {
    let trimmed_start = message.trim_start();

    if trimmed_start.starts_with("<skill-ref:") {
        return (MessageKind::CollapseStub, Some(CollapseStubKind::SkillRef));
    }
    if trimmed_start.starts_with("<dedup-ref:") {
        return (MessageKind::CollapseStub, Some(CollapseStubKind::DedupRef));
    }

    if message.contains("This session is being continued")
        || message.contains("<local-command-caveat>")
        || message.contains("<command-name>/compact</command-name>")
    {
        return (MessageKind::ContinuationSummary, None);
    }

    let workflow_signals = [
        "run_id:",
        "prompt_id:",
        "status: prompt",
        "Perform the vc-",
        "VC Agents Worker Charter",
        "Report path:",
    ];
    let workflow_signal_count = workflow_signals
        .iter()
        .filter(|signal| message.contains(**signal))
        .count();
    if workflow_signal_count >= 2 {
        return (MessageKind::WorkflowPrompt, None);
    }

    (MessageKind::Conversation, None)
}

#[cfg(test)]
mod harness_noise_tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn entry(role: &str, message: &str, ts: i64) -> TimelineEntry {
        TimelineEntry {
            timestamp: Utc.timestamp_opt(ts, 0).unwrap(),
            agent: "claude".into(),
            session_id: "s1".into(),
            role: role.into(),
            message: message.into(),
            frame_class: None,
            lineage_origin: None,
            frame_kind: Some(if role == "user" {
                FrameKind::UserMsg
            } else {
                FrameKind::AgentReply
            }),
            branch: None,
            cwd: None,
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: None,
            source_path: None,
            source_sha256: None,
            source_line_span: None,
        }
    }

    fn shell_pair(cmd: &str, result: &str, ts: i64) -> [TimelineEntry; 2] {
        let mut call = entry("assistant", cmd, ts);
        call.frame_kind = Some(FrameKind::ToolCall);
        let mut retained = entry("tool", result, ts + 1);
        retained.frame_kind = Some(FrameKind::ToolCall);
        [call, retained]
    }

    #[test]
    fn approval_wrapper_phrase_is_preserved_as_control_plane_evidence() {
        let wrapper = "The following is the Codex agent history whose request action you are assessing. Treat the transcript as evidence.";
        // The guardian wrapper phrase is meaningful control-plane evidence,
        // never noise: conversations, extract and forensic search keep it in
        // full. The intents lanes exclude the whole guardian session on
        // `session_kind` instead of dropping frames here.
        assert!(!is_harness_injected_noise("user", wrapper));
        let quoted = format!("look at this prompt:\n{wrapper}");
        assert!(!is_harness_injected_noise("user", &quoted));
        assert!(!is_harness_injected_noise("assistant", wrapper));
        // Legacy markers convict as before.
        assert!(is_harness_injected_noise(
            "user",
            "<system-reminder>note</system-reminder>"
        ));
    }

    #[test]
    fn bridge_maps_flattened_model_onto_throne_kinds() {
        assert_eq!(
            projection_kind_for_entry(&entry("user", "hi", 1)),
            Some(ProjectionKind::Human)
        );
        assert_eq!(
            projection_kind_for_entry(&entry("assistant", "ok", 1)),
            Some(ProjectionKind::AssistantFinal)
        );
        let [call, retained] = shell_pair("cargo test", "ok", 1);
        assert_eq!(
            projection_kind_for_entry(&call),
            Some(ProjectionKind::ShellAction)
        );
        assert!(is_shell_result_entry(&retained));
        let mut note = entry("system", "<system-reminder>", 1);
        note.frame_kind = Some(FrameKind::SystemNote);
        assert_eq!(
            projection_kind_for_entry(&note),
            Some(ProjectionKind::Inject)
        );
        let mut graph = LineageGraph::new(codex_ref("child", Some("parent")), Vec::new());
        assert!(graph.attach_parent(
            "child",
            codex_ref("parent", None),
            LineageEdgeKind::DeclaredFork,
            true,
            Vec::new(),
        ));
        let lineage = lineage_entries("codex", &graph, Utc.timestamp_opt(1, 0).unwrap());
        assert_eq!(
            projection_kind_for_entry(&lineage[0]),
            Some(ProjectionKind::LineageMeta)
        );
        assert_eq!(
            lineage[0].message,
            "lineage[0]: codex child <- parent via declared_fork"
        );
        assert!(
            lineage[1]
                .message
                .starts_with("lineage[1]: codex parent (root; no parent pointer)")
        );
    }

    fn codex_ref(thread: &str, forked_from: Option<&str>) -> ProviderConversationRef {
        ProviderConversationRef::Codex {
            tree_session_id: thread.to_owned(),
            thread_id: Some(thread.to_owned()),
            forked_from_id: forked_from.map(str::to_owned),
            parent_thread_id: None,
            window_id: None,
            unobserved: Vec::new(),
        }
    }

    fn claude_ref(session: &str) -> ProviderConversationRef {
        ProviderConversationRef::Claude {
            session_id: session.to_owned(),
            agent_id: None,
            unobserved: Vec::new(),
        }
    }

    fn classed(role: &str, message: &str, ts: i64, class: FrameClass) -> TimelineEntry {
        let mut entry = entry(role, message, ts);
        entry.frame_kind = class.turn_kind().map(|kind| match kind {
            aicx_parser::engine::TurnKind::UserMsg => FrameKind::UserMsg,
            aicx_parser::engine::TurnKind::AgentReply => FrameKind::AgentReply,
            aicx_parser::engine::TurnKind::InternalThought => FrameKind::InternalThought,
            aicx_parser::engine::TurnKind::ToolCall | aicx_parser::engine::TurnKind::ToolResult => {
                FrameKind::ToolCall
            }
            aicx_parser::engine::TurnKind::SystemNote => FrameKind::SystemNote,
        });
        entry.frame_class = Some(class);
        entry
    }

    #[test]
    fn carried_frame_class_wins_over_frame_kind_and_role() {
        use aicx_parser::engine::{HumanChannel, Known};
        // EchoSeal used to arrive as `UserMsg` and was indistinguishable
        // from direct human speech; with the class carried it is its own
        // kind. The razor admits it (it is the operator's speech, W4
        // recovery); `--kind human` narrows to the direct channel.
        let echo = classed(
            "user",
            "sealed later",
            1,
            FrameClass::EchoSeal {
                seal_ts: Known::unknown(),
                channel: HumanChannel::EchoBus,
            },
        );
        assert_eq!(
            projection_kind_for_entry(&echo),
            Some(ProjectionKind::EchoSeal)
        );
        assert!(spec_admits_entry(&ProjectionSpec::default(), &echo));
        let direct_only = ProjectionSpec {
            kinds: vec![ProjectionKind::Human],
            ..ProjectionSpec::default()
        };
        assert!(!spec_admits_entry(&direct_only, &echo));
        let dialog = ProjectionSpec {
            dialog: true,
            ..ProjectionSpec::default()
        };
        assert!(spec_admits_entry(&dialog, &echo));

        // InterAgent rides the system lane (`SystemNote`) but is selected by
        // class, never rendered as assistant, never admitted by the razor.
        let inter = classed(
            "system",
            "task handed over",
            2,
            FrameClass::InterAgent {
                sender: "codex".into(),
                task: "t1".into(),
                message_type: "dispatch".into(),
            },
        );
        assert_eq!(
            projection_kind_for_entry(&inter),
            Some(ProjectionKind::InterAgent)
        );
        assert_eq!(
            projection_role_for_entry(&inter),
            Some(ProjectionRole::System)
        );
        assert!(!spec_admits_entry(&ProjectionSpec::default(), &inter));
        let only_inter = ProjectionSpec {
            kinds: vec![ProjectionKind::InterAgent],
            roles: vec![ProjectionRole::System],
            ..ProjectionSpec::default()
        };
        assert!(spec_admits_entry(&only_inter, &inter));

        // LineageMeta from the model is its own kind, not `Inject`.
        let lineage = classed(
            "system",
            "child",
            3,
            FrameClass::LineageMeta {
                session_id: "child".into(),
                forked_from_id: Some("parent".into()),
            },
        );
        assert_eq!(
            projection_kind_for_entry(&lineage),
            Some(ProjectionKind::LineageMeta)
        );
        // A class-less entry still goes through the string bridge.
        let mut plain = entry("system", "reminder", 4);
        plain.frame_kind = Some(FrameKind::SystemNote);
        assert_eq!(
            projection_kind_for_entry(&plain),
            Some(ProjectionKind::Inject)
        );
    }

    /// Fixture shaped after `fork-vs-parent-user-messages-side-by-side.md`
    /// (2026-08-27): parent `b92324bf` and fork `fbf5c7b2` share a 12-record
    /// prefix with identical UUIDs; the fork continues with its own turns
    /// and the parent with its own. The shared prefix is counted once.
    #[test]
    fn fork_prefix_is_inherited_once_and_parent_branch_is_tagged() {
        let shared: Vec<TimelineEntry> = (0..12)
            .map(|i| entry("user", &format!("shared prefix record {i}"), 1_000 + i))
            .collect();
        let mut fork = shared.clone();
        fork.extend((0..5).map(|i| entry("user", &format!("fork only {i}"), 5_000 + i)));
        let mut parent = shared.clone();
        parent.extend((0..3).map(|i| entry("user", &format!("parent only {i}"), 6_000 + i)));
        for entry in &mut fork {
            entry.session_id = "fbf5c7b2".into();
        }
        for entry in &mut parent {
            entry.session_id = "b92324bf".into();
        }

        let parent_ref = claude_ref("b92324bf");
        let merged = merge_inherited(fork, parent, &parent_ref, LineageEdgeKind::SharedPrefix);
        assert_eq!(merged.inherited_from_parent, 12);
        assert_eq!(merged.parent_only, 3);
        assert_eq!(
            merged.entries.len(),
            12 + 5 + 3,
            "nothing doubled, nothing dropped"
        );
        let inherited = merged
            .entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry.lineage_origin,
                    Some(EntryOrigin::InheritedFrom { ref via, .. }) if via == "shared_prefix"
                )
            })
            .count();
        assert_eq!(inherited, 12);
        assert_eq!(
            merged
                .entries
                .iter()
                .filter(|entry| matches!(entry.lineage_origin, Some(EntryOrigin::Own)))
                .count(),
            5
        );
        assert_eq!(
            merged
                .entries
                .iter()
                .filter(|entry| matches!(
                    entry.lineage_origin,
                    Some(EntryOrigin::ParentOnly { .. })
                ))
                .count(),
            3
        );
        // Every inherited record names the parent by its tagged ref.
        assert!(
            merged
                .entries
                .iter()
                .all(|entry| match &entry.lineage_origin {
                    Some(EntryOrigin::InheritedFrom { conversation, .. }) =>
                        conversation == &parent_ref,
                    _ => true,
                })
        );
    }

    #[test]
    fn mixed_scope_refuses_single_history_by_default() {
        let mut a = entry("user", "work on LV1", 1);
        a.cwd = Some("/repos/loctree-suite".into());
        a.branch = Some("main".into());
        let mut b = entry("user", "fix the installer", 2);
        b.cwd = Some("/repos/vibecrafted".into());
        b.branch = Some("main".into());
        let report = scope_report_for_entries(&[a.clone(), b]);
        assert_eq!(report.status, ScopeStatus::MixedCandidate);
        assert_eq!(report.cwds.len(), 2);
        let refusal = refuse_mixed_workstream(AgentKind::Claude, "s1", &report, false)
            .expect("mixed candidate refuses by default");
        assert_eq!(refusal.tag(), "mixed_workstream");
        assert!(refuse_mixed_workstream(AgentKind::Claude, "s1", &report, true).is_none());

        let homogeneous = scope_report_for_entries(&[a]);
        assert_eq!(homogeneous.status, ScopeStatus::NoDriftObserved);
        assert!(refuse_mixed_workstream(AgentKind::Claude, "s1", &homogeneous, false).is_none());
        let unknown = scope_report_for_entries(&[entry("user", "no cwd", 3)]);
        assert_eq!(unknown.status, ScopeStatus::Unknown);
    }

    /// The refusal gate and the project filter must answer ONE question.
    /// Gating on `ScopeStatus` convicted an ordinary branch switch inside a
    /// single checkout, and acquitted a session whose only scope `.aicxignore`
    /// had hidden — wrong in both directions at once.
    #[test]
    fn the_refusal_gate_follows_scope_not_branch_drift() {
        let mut first = entry("user", "work on main", 1);
        first.cwd = Some("/repos/vista".into());
        first.branch = Some("main".into());
        let mut second = entry("user", "work on the feature branch", 2);
        second.cwd = Some("/repos/vista".into());
        second.branch = Some("agent/feature".into());
        let branch_drift = scope_report_for_entries(&[first, second]);

        assert_eq!(
            branch_drift.status,
            ScopeStatus::MixedCandidate,
            "the generic status still reports branch drift"
        );
        assert!(!branch_drift.scope_mixed(), "but it is one checkout");
        assert!(
            refuse_mixed_workstream(AgentKind::Claude, "s1", &branch_drift, false).is_none(),
            "a branch switch inside one checkout must keep its history"
        );

        let mut hidden = scope_report_for_entries(&[entry("user", "no cwd evidence", 3)]);
        hidden.hidden_scopes = 1;
        assert_ne!(
            hidden.status,
            ScopeStatus::MixedCandidate,
            "status cannot see what the privacy filter removed"
        );
        assert!(
            refuse_mixed_workstream(AgentKind::Claude, "s1", &hidden, false).is_some(),
            "a hidden scope must still refuse a single-history distill"
        );
    }

    #[test]
    fn scope_conflict_frames_make_the_span_a_mixed_candidate() {
        let mut conflicted = entry("user", "worked in two repos at once", 1);
        conflicted.cwd = None;
        conflicted.scope_conflict = true;
        let report = scope_report_for_entries(std::slice::from_ref(&conflicted));
        assert_eq!(report.status, ScopeStatus::MixedCandidate);
        assert_eq!(report.conflicts, 1);
        // A conflict counts even beside otherwise homogeneous evidence.
        let mut vista = entry("user", "regular vista turn", 2);
        vista.cwd = Some("/repos/vista".into());
        let report = scope_report_for_entries(&[conflicted, vista]);
        assert_eq!(report.status, ScopeStatus::MixedCandidate);
        assert_eq!(report.conflicts, 1);
    }

    /// Review question: why does the report not join `scope_unattributed` the
    /// way the parser model does? Because this status is the mixing signal —
    /// the `scope_status=mixed_candidate` evidence line keys on it — while an
    /// unattributed frame is withheld on its own by the project filter. An
    /// unplaceable window must not wipe the mixing signal of a braided session.
    #[test]
    fn an_unattributed_frame_does_not_mask_a_mixed_span() {
        let mut unplaced = entry("user", "ran somewhere this host cannot place", 1);
        unplaced.cwd = None;
        unplaced.scope_unattributed = true;
        let mut vista = entry("user", "regular vista turn", 2);
        vista.cwd = Some("/repos/vista".into());
        let mut fleet = entry("user", "turn in the other checkout", 3);
        fleet.cwd = Some("/repos/fleet-bus".into());
        let report = scope_report_for_entries(&[unplaced.clone(), vista, fleet]);
        assert_eq!(report.status, ScopeStatus::MixedCandidate);
        assert!(report.scope_mixed());

        let mut conflicted = entry("user", "worked in two repos at once", 4);
        conflicted.cwd = None;
        conflicted.scope_conflict = true;
        let report = scope_report_for_entries(&[unplaced, conflicted]);
        assert_eq!(report.status, ScopeStatus::MixedCandidate);
        assert_eq!(report.conflicts, 1);
    }

    /// Finding: the session scope counted distinct cwd STRINGS, so a session
    /// that `cd`-ed from `/repo` into `/repo/pkg` read as mixed and its
    /// cwd-less frames were dropped from project results. Repositories are
    /// counted instead; a nested checkout still counts on its own.
    #[test]
    fn subdirectories_of_one_checkout_are_one_scope() {
        let root = std::env::temp_dir().join(format!(
            "aicx-scope-report-subdirs-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let nested = repo.join("vendor").join("fleet-bus");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("pkg")).unwrap();
        std::fs::create_dir_all(nested.join(".git")).unwrap();
        let at = |cwd: &str, ts: i64| {
            let mut frame = entry("user", "turn", ts);
            frame.cwd = Some(cwd.to_owned());
            frame
        };
        let top = repo.display().to_string();
        let pkg = repo.join("pkg").display().to_string();

        let report = scope_report_for_entries(&[at(&top, 1), at(&pkg, 2)]);
        assert_eq!(
            report.cwds.len(),
            2,
            "both spellings stay visible as evidence"
        );
        assert!(
            !report.scope_mixed(),
            "one checkout is one scope: {report:?}"
        );
        assert!(!report.scope_foreign_to(Some(&top)));

        let report = scope_report_for_entries(&[at(&top, 1), at(&nested.display().to_string(), 2)]);
        assert!(
            report.scope_mixed(),
            "a nested checkout is its own repository"
        );

        // Finding: a directory that no longer exists is not a second
        // repository while the checkout containing it was observed — from its
        // root or from a subdirectory, in either order.
        let gone = repo.join("target").join("tmp-build").display().to_string();
        assert!(
            !scope_report_for_entries(&[at(&top, 1), at(&gone, 2)]).scope_mixed(),
            "a deleted build dir inside the checkout is the same repository"
        );
        assert!(
            !scope_report_for_entries(&[at(&gone, 1), at(&pkg, 2)]).scope_mixed(),
            "absorbed through the checkout root, not only the recorded spelling"
        );

        // Nothing resolves on this host: spelling is the only evidence left.
        let historical = |cwd: &str| at(cwd, 3);
        assert!(
            !scope_report_for_entries(&[
                historical("/aicx-scope-nowhere/repo"),
                historical("/aicx-scope-nowhere/repo/pkg"),
            ])
            .scope_mixed()
        );
        assert!(
            scope_report_for_entries(&[
                historical("/aicx-scope-nowhere/repo/pkg"),
                historical("/aicx-scope-nowhere/other"),
            ])
            .scope_mixed()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Finding: `.aicxignore` removes frames BEFORE the report is built, so a
    /// session whose baseline is hidden looks homogeneous — one foreign cwd
    /// plus cwd-less frames — and the cwd-less frames then inherit the
    /// cataloged project. The count of hidden scopes travels so the report
    /// stays honest; the hidden path deliberately does not.
    #[test]
    fn a_hidden_baseline_cannot_make_a_mixed_session_look_homogeneous() {
        let mut foreign = entry("user", "work in the other checkout", 1);
        foreign.cwd = Some("/repos/fleet-bus".into());
        let mut report = scope_report_for_entries(&[foreign]);
        assert!(
            !report.scope_mixed(),
            "one visible cwd is homogeneous on its own"
        );

        // The privacy filter removed the baseline's frames before we looked.
        report.hidden_scopes = 1;
        assert!(report.scope_mixed());
        assert_eq!(
            report.cwds,
            vec!["/repos/fleet-bus".to_string()],
            "the hidden repository is counted, never named"
        );
    }

    /// Finding: `.aicxignore` removes the session's ONLY cwd-bearing frames.
    /// What is left has no visible scope at all, so every count-based test
    /// reads homogeneous — while we positively know a hidden checkout was
    /// here. The cwd-less remainder must not inherit the catalog bucket.
    #[test]
    fn a_solely_hidden_scope_still_blocks_bucket_inheritance() {
        let bare = entry("user", "no cwd evidence on this frame", 1);
        let mut report = scope_report_for_entries(&[bare]);
        assert!(
            report.cwds.is_empty(),
            "nothing visible survived the filter"
        );
        assert!(
            !report.scope_mixed(),
            "a single hidden scope is not 'more than one scope'"
        );

        report.hidden_scopes = 1;
        assert!(
            report.scope_foreign_to(Some("/repos/vista")),
            "a hidden scope is evidence of another checkout, not absence of evidence"
        );
        assert!(
            report.scope_foreign_to(None),
            "and it holds with no cataloged baseline to compare against"
        );
    }

    /// Finding: a session re-scoped wholesale to ONE foreign checkout has a
    /// single cwd and no conflict, so it is internally homogeneous and every
    /// frame of it belongs to another repository. Whole-session attribution
    /// must not stamp it with the cataloged row's project.
    #[test]
    fn a_session_wholly_inside_a_foreign_checkout_is_still_foreign() {
        let mut frame = entry("user", "all of this ran elsewhere", 1);
        frame.cwd = Some("/repos/fleet-bus".into());
        let report = scope_report_for_entries(&[frame]);

        assert!(!report.scope_mixed(), "one cwd, no conflict");
        assert!(
            report.scope_foreign_to(Some("/repos/vista")),
            "homogeneous is not the same fact as belonging here"
        );
        assert!(!report.scope_foreign_to(Some("/repos/fleet-bus")));

        // A frame that ran in a subdirectory of the cataloged checkout is
        // still that checkout — membership runs observed-cwd INTO baseline.
        let mut subdir = entry("user", "ran in a crate dir", 2);
        subdir.cwd = Some("/repos/vista/crates/api".into());
        let inside = scope_report_for_entries(&[subdir]);
        assert!(!inside.scope_foreign_to(Some("/repos/vista")));

        // Without a cataloged checkout there is nothing to prove membership
        // AGAINST — which is not the same as proving membership. A row with a
        // project but no cwd would otherwise publish the whole session under
        // that project while the per-frame census lane rejected the very same
        // cwds, the two lanes disagreeing about one session.
        assert!(report.scope_foreign_to(None));
        assert!(report.scope_foreign_to(Some("   ")));

        // Nothing observed, nothing claimed: a session with no cwd evidence
        // at all is not made foreign by the absence of a baseline.
        let silent = scope_report_for_entries(&[entry("user", "no cwd anywhere", 3)]);
        assert!(!silent.scope_foreign_to(None));
    }

    #[test]
    fn razor_spec_admits_speech_and_shell_but_not_inject() {
        let spec = ProjectionSpec::default();
        assert!(spec_admits_entry(&spec, &entry("user", "hi", 1)));
        assert!(spec_admits_entry(&spec, &entry("assistant", "ok", 1)));
        let mut note = entry("system", "reminder", 1);
        note.frame_kind = Some(FrameKind::SystemNote);
        assert!(!spec_admits_entry(&spec, &note));
        let user_only = spec_for_user_only(true);
        assert!(user_only.emits_role(ProjectionRole::Human));
        assert!(!spec_admits_entry(&user_only, &entry("assistant", "ok", 1)));
        let [call, _] = shell_pair("cargo test", "ok", 1);
        assert!(!spec_admits_entry(&user_only, &call));
    }

    #[test]
    fn fold_renders_shell_stub_by_default_and_body_on_result_full() {
        let [call, retained] = shell_pair("cargo test --workspace", "one\ntwo\nthree", 1);
        let razor = fold_shell_results(
            vec![call.clone(), retained.clone()],
            &ProjectionSpec::default(),
        );
        assert_eq!(razor.len(), 1);
        assert!(
            razor[0]
                .message
                .starts_with("$ cargo test --workspace [3 lines, sha256:")
        );
        let full = ProjectionSpec {
            result: ResultBody::Full,
            ..ProjectionSpec::default()
        };
        let folded = fold_shell_results(vec![call, retained], &full);
        assert_eq!(
            folded[0].message,
            "$ cargo test --workspace\none\ntwo\nthree"
        );
        // Orphan result without a command is not speech.
        let [_, orphan] = shell_pair("x", "orphan", 5);
        assert!(fold_shell_results(vec![orphan], &ProjectionSpec::default()).is_empty());
    }

    #[test]
    fn project_conversation_keeps_shell_stub_in_razor_view() {
        let [call, retained] = shell_pair("ls", "a\nb", 1);
        let entries = vec![
            entry("user", "run ls", 0),
            call,
            retained,
            entry("assistant", "done", 3),
        ];
        let projection = project_conversation(&entries, &[], &ProjectionSpec::default());
        let messages: Vec<&str> = projection
            .messages
            .iter()
            .map(|m| m.message.as_str())
            .collect();
        assert_eq!(messages.len(), 3);
        assert!(messages[1].starts_with("$ ls [2 lines, sha256:"));
        let user_only = project_conversation(&entries, &[], &spec_for_user_only(true));
        assert_eq!(user_only.messages.len(), 1);
        assert_eq!(user_only.messages[0].message, "run ls");
    }

    #[test]
    fn window_hours_narrows_the_view_only() {
        let mut spec = ProjectionSpec::default();
        spec.window.hours = Some(1);
        let now = Utc.timestamp_opt(10_000, 0).unwrap();
        assert!(entry_in_window(&spec, &entry("user", "fresh", 9_000), now));
        assert!(!entry_in_window(&spec, &entry("user", "stale", 1), now));
        assert!(entry_in_window(
            &ProjectionSpec::default(),
            &entry("user", "any", 1),
            now
        ));
    }

    #[test]
    fn result_and_kind_tokens_refuse_unknown_values() {
        assert_eq!(parse_result_body_token("none"), Ok(ResultBody::None));
        assert_eq!(parse_result_body_token("head=3"), Ok(ResultBody::Head(3)));
        assert_eq!(parse_result_body_token("full"), Ok(ResultBody::Full));
        assert!(parse_result_body_token("tail=3").is_err());
        assert_eq!(
            parse_kind_tokens(&["human,echo_seal".to_string(), "inter_agent".to_string()]),
            Ok(vec![
                ProjectionKind::Human,
                ProjectionKind::EchoSeal,
                ProjectionKind::InterAgent
            ])
        );
        assert!(parse_kind_tokens(&["conversations".to_string()]).is_err());
    }

    #[test]
    fn drops_head_anchored_slash_command_and_skill_body() {
        let entries = vec![
            entry(
                "user",
                "<command-message>vc-init</command-message>\n<command-name>/vc-init</command-name>\n\nBase directory for this skill: /Users/x/.claude/skills/vc-init\n# vc-init — Technical Due Diligence",
                1,
            ),
            entry("assistant", "Sure, here is the plan.", 2),
        ];
        let projection = to_conversation_with_stats(&entries, &[]);
        assert_eq!(projection.messages.len(), 1);
        assert_eq!(projection.messages[0].role, "assistant");
        assert!(
            !projection
                .messages
                .iter()
                .any(|m| m.message.contains("Base directory for this skill"))
        );
    }

    #[test]
    fn drops_local_command_io_turns() {
        let entries = vec![
            entry(
                "user",
                "<local-command-caveat>Caveat: generated while running local commands.</local-command-caveat>\n<bash-input>git status</bash-input>",
                1,
            ),
            entry("user", "<bash-stdout>working tree clean</bash-stdout>", 2),
            entry("assistant", "Looks clean.", 3),
        ];
        let projection = to_conversation_with_stats(&entries, &[]);
        assert_eq!(projection.messages.len(), 1);
        assert_eq!(projection.messages[0].message, "Looks clean.");
    }

    #[test]
    fn preserves_pasted_transcript_with_markers_mid_body() {
        // A genuine user turn that pastes a prior transcript containing harness
        // markers deeper in the body must be preserved — the markers are not at
        // the head, so this is real conversation, not a harness injection.
        let pasted = "Analyze this transcript please:\n\n> <command-name>/foo</command-name>\n> <local-command-caveat>noise</local-command-caveat>\nWhat do you make of it?";
        let entries = vec![entry("user", pasted, 1)];
        let projection = to_conversation_with_stats(&entries, &[]);
        assert_eq!(projection.messages.len(), 1);
        assert_eq!(projection.messages[0].message, pasted);
    }

    #[test]
    fn classifies_head_blockquote_as_pasted_reference() {
        assert_eq!(
            intent_line_modality("user", "> intent: ship the mirrored plan"),
            IntentLineModality::PastedReference
        );
    }

    #[test]
    fn classifies_head_pasted_text_placeholder_as_pasted_reference() {
        assert_eq!(
            intent_line_modality("user", "[Pasted text #1 +12 lines] Let's ship it"),
            IntentLineModality::PastedReference
        );
    }

    #[test]
    fn classifies_zadanie_head_as_typed_directive() {
        assert_eq!(
            intent_line_modality("user", "Zadanie: dopnij modality gate"),
            IntentLineModality::TypedDirective
        );
    }

    #[test]
    fn preserves_typed_directive_with_reference_markers_mid_body() {
        let line = "Zadanie: analyze quoted material, not as command\n\n> intent: old plan\n[Pasted text #2 +4 lines]";
        assert_eq!(
            intent_line_modality("user", line),
            IntentLineModality::TypedDirective
        );
    }

    #[test]
    fn preserves_assistant_authored_skill_and_hook_content() {
        // Skill-creation / hook-development: assistant authoring skill bodies or
        // hook code is real conversation. Only user-role harness injections are
        // dropped, so assistant content is never matched.
        let entries = vec![entry(
            "assistant",
            "<command-name>/foo</command-name>\nBase directory for this skill: ./skills/foo\nHere is the hook body I propose.",
            1,
        )];
        let projection = to_conversation_with_stats(&entries, &[]);
        assert_eq!(projection.messages.len(), 1);
        assert_eq!(projection.messages[0].role, "assistant");
    }

    #[test]
    fn drops_standalone_skill_body_but_keeps_pasted_transcript_quoting_it() {
        let standalone_skill_body = "Base directory for this skill: /Users/x/.claude/skills/vc-init\n\n# vc-init — Technical Due Diligence\n\nThis is harness-injected skill content.";
        // A pasted transcript that QUOTES a skill body deeper in the body must
        // survive: it does not start with the skill-body signature.
        let pasted = "1\t# Conversation Transcript\n2\t\n3\tBase directory for this skill: /Users/x/.claude/skills/vc-init\nPASTED_KEEP";
        let entries = vec![
            entry("user", standalone_skill_body, 1),
            entry("user", pasted, 2),
        ];
        let projection = to_conversation_with_stats(&entries, &[]);
        assert_eq!(projection.messages.len(), 1);
        assert_eq!(projection.harness_noise_dropped, 1);
        assert!(projection.messages[0].message.contains("PASTED_KEEP"));
        assert!(
            !projection.messages[0]
                .message
                .starts_with("Base directory for this skill")
        );
    }

    #[test]
    fn drops_system_reminder_injection_keeps_real_question() {
        let entries = vec![
            entry("user", "<system-reminder>hook fired</system-reminder>", 1),
            entry("user", "What does store.rs do?", 2),
        ];
        let projection = to_conversation_with_stats(&entries, &[]);
        assert_eq!(projection.messages.len(), 1);
        assert_eq!(projection.messages[0].message, "What does store.rs do?");
    }
}

/// `--agent-commands` / `--user-commands` / `--kind shell_action` over real
/// Claude and Codex records, through the path `extract` runs: parse ->
/// `timeline_entries_from_model` -> `fold_shell_results` ->
/// `apply_projection_at` (aicx-problems 2026-10-13: the agent lane admitted
/// nothing for any provider, and Codex agent runs never reached
/// `shell_action` at all).
#[cfg(all(test, feature = "app"))]
mod agent_command_lane_tests {
    use super::*;
    use aicx_parser::engine::{SourceArtifact, SourceFraming, SourceHandle};

    fn entries_for(agent: AgentKind, session: &str, body: &str) -> Vec<TimelineEntry> {
        let artifact = SourceArtifact::memory(
            "session.jsonl",
            body.as_bytes().to_vec(),
            SourceFraming::JsonLines,
        )
        .expect("memory artifact");
        let handle = SourceHandle::new(agent, session, Some(session.to_owned()), vec![artifact])
            .expect("source handle");
        let parsed = crate::parser_dispatch::parse_handle(&handle).expect("parse");
        crate::output::timeline_entries_from_model(parsed.model())
    }

    /// One extract invocation: the flags resolved the way the CLI resolves
    /// them, `--result full` so the joined output is visible.
    fn extract(entries: &[TimelineEntry], flags: AxisFlags) -> Vec<String> {
        let mut spec = ProjectionSpec {
            result: ResultBody::Full,
            ..ProjectionSpec::default()
        };
        apply_axis_flags(&mut spec, &flags).expect("flags resolve");
        let mut folded = fold_shell_results(entries.to_vec(), &spec);
        apply_projection_at(&mut folded, &spec, Utc::now());
        folded.into_iter().map(|entry| entry.message).collect()
    }

    fn agent_commands() -> AxisFlags {
        AxisFlags {
            agent_commands: true,
            ..AxisFlags::default()
        }
    }

    fn user_commands() -> AxisFlags {
        AxisFlags {
            user_commands: true,
            ..AxisFlags::default()
        }
    }

    fn kinds(kinds: &[&str]) -> AxisFlags {
        AxisFlags {
            kinds: kinds.iter().map(|kind| (*kind).to_owned()).collect(),
            ..AxisFlags::default()
        }
    }

    const CLAUDE_SESSION: &str = "55555555-5555-4555-8555-555555555555";

    fn claude_rows() -> String {
        let row = |kind: &str, ts: &str, message: serde_json::Value| {
            serde_json::json!({
                "type": kind,
                "sessionId": CLAUDE_SESSION,
                "cwd": "/repo/alpha",
                "gitBranch": "main",
                "timestamp": ts,
                "message": message,
            })
        };
        [
            row(
                "user",
                "2026-10-13T17:00:00Z",
                serde_json::json!({"role": "user", "content": "uruchom testy"}),
            ),
            // Parallel calls; the results come back in another order.
            row(
                "assistant",
                "2026-10-13T17:00:01Z",
                serde_json::json!({"role": "assistant", "model": "claude-opus-5", "content": [
                    {"type": "tool_use", "id": "toolu_test", "name": "Bash",
                     "input": {"command": "cargo test --workspace"}},
                    {"type": "tool_use", "id": "toolu_echo", "name": "Bash",
                     "input": {"command": "echo done"}},
                ]}),
            ),
            row(
                "user",
                "2026-10-13T17:00:09Z",
                serde_json::json!({"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_echo", "content": "done"},
                    {"type": "tool_result", "tool_use_id": "toolu_test",
                     "content": "test result: ok. 3 passed"},
                ]}),
            ),
            row(
                "assistant",
                "2026-10-13T17:00:10Z",
                serde_json::json!({"role": "assistant", "model": "claude-opus-5",
                    "content": [{"type": "text", "text": "Testy przechodza."}]}),
            ),
        ]
        .iter()
        .map(|row| format!("{row}\n"))
        .collect()
    }

    #[test]
    fn claude_bash_calls_fill_the_agent_command_lane_with_their_own_results() {
        let entries = entries_for(AgentKind::Claude, CLAUDE_SESSION, &claude_rows());
        let agent_lane = vec![
            "$ cargo test --workspace\ntest result: ok. 3 passed".to_owned(),
            "$ echo done\ndone".to_owned(),
        ];

        // Before: `no entries were extractable`. Each command renders with the
        // result its own `tool_use` id answered, not the adjacent row.
        assert_eq!(extract(&entries, agent_commands()), agent_lane);
        // `--kind shell_action` (both executors) shows the same runs.
        assert_eq!(extract(&entries, kinds(&["shell_action"])), agent_lane);
        // A Claude session holds no command the operator ran.
        assert!(extract(&entries, user_commands()).is_empty());
        // Both executors asked for at once is one question, not a conflict.
        assert_eq!(
            extract(
                &entries,
                AxisFlags {
                    user_commands: true,
                    agent_commands: true,
                    ..AxisFlags::default()
                }
            ),
            agent_lane
        );
        // The razor default keeps speech and the folded runs in order; no
        // result twin and no agent `echo` reaches the operator lane.
        assert_eq!(
            extract(&entries, AxisFlags::default()),
            [
                vec!["uruchom testy".to_owned()],
                agent_lane.clone(),
                vec!["Testy przechodza.".to_owned()]
            ]
            .concat()
        );
        assert_eq!(
            extract(&entries, kinds(&["human", "echo_seal"])),
            vec!["uruchom testy".to_owned()]
        );
    }

    fn codex_rows() -> String {
        [
            r#"{"timestamp":"2026-10-13T17:00:00Z","type":"session_meta","payload":{"id":"codex-agent-lane","cwd":"/repo"}}"#,
            r#"{"timestamp":"2026-10-13T17:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"odpal testy"}]}}"#,
            r#"{"timestamp":"2026-10-13T17:00:02Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"c1","arguments":"{\"cmd\":\"cargo test\"}"}}"#,
            r#"{"timestamp":"2026-10-13T17:00:03Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","call_id":"c2","arguments":"{\"cmd\":\"echo done\"}"}}"#,
            r#"{"timestamp":"2026-10-13T17:00:04Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c3","input":"await tools.exec_command({cmd:\"git status\"});"}}"#,
            r#"{"timestamp":"2026-10-13T17:00:05Z","type":"response_item","payload":{"type":"function_call","name":"update_plan","call_id":"c4","arguments":"{\"plan\":[]}"}}"#,
            r#"{"timestamp":"2026-10-13T17:00:06Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c2","output":"done"}}"#,
            r#"{"timestamp":"2026-10-13T17:00:07Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"test result: ok"}}"#,
            r#"{"timestamp":"2026-10-13T17:00:08Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c4","output":"Plan updated"}}"#,
            r#"{"timestamp":"2026-10-13T17:00:09Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c3","output":"On branch main"}}"#,
            r#"{"timestamp":"2026-10-13T17:00:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<user_shell_command>\n<command>\npsa loctree\n</command>\n<result>\nExit code: 0\n</result>\n</user_shell_command>"}]}}"#,
        ]
        .iter()
        .map(|row| format!("{row}\n"))
        .collect()
    }

    #[test]
    fn codex_exec_and_shell_calls_split_from_the_operators_commands() {
        let entries = entries_for(AgentKind::Codex, "codex-agent-lane", &codex_rows());
        let agent_lane = vec![
            "$ cargo test\ntest result: ok".to_owned(),
            "$ echo done\ndone".to_owned(),
            "$ await tools.exec_command({cmd:\"git status\"});\nOn branch main".to_owned(),
        ];

        // Before: zero of the agent's runs; `update_plan` runs no command.
        assert_eq!(extract(&entries, agent_commands()), agent_lane);
        // The operator's envelope is the only human command.
        let human = extract(&entries, user_commands());
        assert_eq!(human.len(), 1);
        assert!(human[0].starts_with("$ psa loctree\n<user_shell_command>"));
        // `--kind shell_action` carries both executors, in record order.
        let all = extract(&entries, kinds(&["shell_action"]));
        assert_eq!(all, [agent_lane, human].concat());
        // The agent's `echo` stays its own run; the operator lane holds only
        // what the operator typed.
        assert_eq!(
            extract(&entries, kinds(&["human", "echo_seal"])),
            vec!["odpal testy".to_owned()]
        );
    }
}
