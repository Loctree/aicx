# Print an optspec for argparse to handle cmd's options that are independent of any subcommand.
function __fish_aicx_global_optspecs
    string join \n v/verbose project-fuzzy source-root= help-full h/help V/version
end

function __fish_aicx_needs_command
    # Figure out if the current invocation already has a command.
    set -l cmd (commandline -opc)
    set -e cmd[1]
    argparse -s (__fish_aicx_global_optspecs) -- $cmd 2>/dev/null
    or return
    if set -q argv[1]
        # Also print the command, so this can be used to figure out what it is.
        echo $argv[1]
        return 1
    end
    return 0
end

function __fish_aicx_using_subcommand
    set -l cmd (__fish_aicx_needs_command)
    test -z "$cmd"
    and return 1
    contains -- $cmd[1] $argv
end

complete -c aicx -n "__fish_aicx_needs_command" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_needs_command" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_needs_command" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_needs_command" -l help-full -d 'Show every command, including the power-user surfaces hidden from the short help (catalog internals, per-agent extractors, intents, migrations, archive readers)'
complete -c aicx -n "__fish_aicx_needs_command" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_needs_command" -s V -l version -d 'Print version'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "completions" -d 'Generate shell completions for the canonical CLI grammar'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "overlay" -d 'Join catalog typed intents to the current Loctree anchor catalog'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "claude" -d 'Extract Claude sessions into local reports'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "codex" -d 'Extract Codex sessions into local reports'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "all" -d 'Extract sessions from all supported agents into local reports'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "extract" -d 'Extract sessions — one at a time, or every compatible source at once'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "conversations" -d 'Batch-export conversation JSON files without writing per-frame card files'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "catalog" -d 'Rebuild the durable extract-era session catalog (no per-frame cards)'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "store" -d 'Rebuild the durable extract-era session catalog (no per-frame cards)'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "ingest" -d 'Ingest operator-owned source documents into the canonical corpus'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "list" -d 'List raw agent session sources on disk (pre-extraction inputs)'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "sources" -d 'Audit and explicitly protect raw source roots'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "sessions" -d 'Discover and list agent sessions on disk (session surface)'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "claims" -d 'Extract agent claims (audit targets) from a session'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "results" -d 'Collect repo evidence for a session\'s claims and verify them'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "clarify" -d 'Generate at most 5 A/B/C decision questions from verified gaps'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "wizard" -d 'Interactive daily-driver entrypoint for catalog, extracts, index, and doctor'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "refs" -d 'List recent extract/catalog inventory under ~/.aicx/'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "state" -d 'Manage extraction dedup state (watermarks and hashes)'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "dashboard" -d 'Generate a searchable HTML dashboard from extracts/catalog, or serve it locally'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "reports" -d 'Browse workflow reports in a standalone HTML explorer'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "corpus" -d 'Audit or repair derived corpus markdown'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "reports-extractor" -d 'Deprecated compatibility shim for `aicx reports`'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "dashboard-serve" -d 'Deprecated compatibility shim for `aicx dashboard --serve`'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "utterances" -d 'List human utterances in a project window, or refuse'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "intents" -d 'Extract structured intents from the durable catalog and allowlisted session sources'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "continuity" -d 'Multi-agent continuity pack: NOW / PEERS / DECISIONS / TASKS / SOURCES / INDEX HEALTH for a project window. Live parse first, census second — never blocked on the embedder'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "tail" -d 'Print recent intents/chunks (snapshot mode); add --follow to stream new arrivals'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "serve" -d 'HTTP serves the dashboard at / and MCP at /mcp on one listener. stdio stays MCP-only'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "init" -d 'Retired compatibility shim; prints migration guidance'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "search" -d 'Search the CURRENT source/extract index. Automatically combine lexical and semantic matches when the published index contains vectors. When no index exists, the only fallback is a bounded recency-ranked filesystem search'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "eval" -d 'Run local evaluation helpers for retrieval/search quality'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "index" -d 'Build the source-driven lexical index (default) or opt-in dense CURRENT with `--semantic`. Use `--dry-run` to preview lexical parsing only'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "maintain" -d 'Run one maintenance pass: hot catalog refresh (full census only when the catalog is absent), then the incremental index'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "config" -d 'Manage `$HOME/.aicx/config.toml` for embedders and endpoints'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "read" -d 'Read one legacy archive chunk by path, file name, or `chunk:<id>` reference'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "open" -d 'Read one legacy archive chunk by path, file name, or `chunk:<id>` reference'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "steer" -d 'Retrieve chunks by metadata from the published CURRENT index'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "migrate" -d 'Migrate legacy ~/.ai-contexters/ artifacts into the AICX legacy archive'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "migrate-intent-schema" -d 'Classify legacy archive chunks into 11-type intent entries and report counts'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "doctor" -d 'Diagnose and optionally repair AICX home health (index, state, legacy archive)'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "health" -d 'Emit the bounded AICX health report as JSON for automation'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "warmup" -d 'Warm/probe the configured local embedder before interactive search'
complete -c aicx -n "__fish_aicx_needs_command" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand completions" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand completions" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand completions" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand completions" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand overlay" -l repo -d 'Repository whose `loct anchors` catalog is the attribution target' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand overlay" -l format -d 'Machine-readable overlay contract format' -r -f -a "json\t''"
complete -c aicx -n "__fish_aicx_using_subcommand overlay" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand overlay" -l rebuild -d 'Re-evaluate every typed claim while preserving persisted intent ids'
complete -c aicx -n "__fish_aicx_using_subcommand overlay" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand overlay" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand overlay" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -s p -l project -d 'Source cwd/project filter(s): narrows session discovery before repo segmentation' -r
complete -c aicx -n "__fish_aicx_using_subcommand claude" -s H -l hours -d 'Hours to look back (default: 48, 0 = all time)' -r
complete -c aicx -n "__fish_aicx_using_subcommand claude" -s o -l output -d 'Output directory for explicit report files' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand claude" -s f -l format -d 'Output format: md, json, both' -r
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l append-to -d 'Append to a single timeline file instead of creating new files' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l rotate -d 'Keep only last N output files (0 = unlimited)' -r
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l project-root -d 'Project root for loctree snapshot (defaults to cwd)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l emit -d 'What to print to stdout: paths, json, none (default: none)' -r -f -a "paths\t'Print legacy archive chunk paths (one per line)'
json\t'Print JSON report (includes the compatibility `store_paths` field)'
none\t'Print nothing to stdout'"
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l full-rescan -d 'Ignore the stored watermark and previously-seen hashes for this run'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l incremental -d 'Legacy no-op: incremental mode is now the default'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l include-assistant -d 'Include assistant messages (legacy flag; now default)'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l loctree -d 'Include loctree snapshot in output'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l force -d 'Force full extraction, ignore dedup hashes'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand claude" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -s p -l project -d 'Source cwd/project filter(s): narrows session discovery before repo segmentation' -r
complete -c aicx -n "__fish_aicx_using_subcommand codex" -s H -l hours -d 'Hours to look back (default: 48, 0 = all time)' -r
complete -c aicx -n "__fish_aicx_using_subcommand codex" -s o -l output -d 'Output directory for explicit report files' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand codex" -s f -l format -d 'Output format: md, json, both' -r
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l append-to -d 'Append to a single timeline file' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l rotate -d 'Keep only last N output files (0 = unlimited)' -r
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l project-root -d 'Project root for loctree snapshot' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l emit -d 'What to print to stdout: paths, json, none (default: none)' -r -f -a "paths\t'Print legacy archive chunk paths (one per line)'
json\t'Print JSON report (includes the compatibility `store_paths` field)'
none\t'Print nothing to stdout'"
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l full-rescan -d 'Ignore the stored watermark and previously-seen hashes for this run'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l incremental -d 'Legacy no-op: incremental mode is now the default'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l include-assistant -d 'Include assistant messages (legacy flag; now default)'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l loctree -d 'Include loctree snapshot'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l force -d 'Force full extraction, ignore dedup hashes'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand codex" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand all" -s p -l project -d 'Source cwd/project filter(s): narrows session discovery before repo segmentation' -r
complete -c aicx -n "__fish_aicx_using_subcommand all" -s H -l hours -d 'Hours to look back (default: 48, 0 = all time)' -r
complete -c aicx -n "__fish_aicx_using_subcommand all" -s o -l output -d 'Output directory for explicit report files' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand all" -l append-to -d 'Append to a single timeline file' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand all" -l rotate -d 'Keep only last N output files (0 = unlimited)' -r
complete -c aicx -n "__fish_aicx_using_subcommand all" -l project-root -d 'Project root for loctree snapshot' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand all" -l emit -d 'What to print to stdout: paths, json, none (default: none)' -r -f -a "paths\t'Print legacy archive chunk paths (one per line)'
json\t'Print JSON report (includes the compatibility `store_paths` field)'
none\t'Print nothing to stdout'"
complete -c aicx -n "__fish_aicx_using_subcommand all" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand all" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand all" -l full-rescan -d 'Ignore the stored watermark and previously-seen hashes for this run'
complete -c aicx -n "__fish_aicx_using_subcommand all" -l incremental -d 'Legacy no-op: incremental mode is now the default'
complete -c aicx -n "__fish_aicx_using_subcommand all" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand all" -l include-assistant -d 'Include assistant messages (legacy flag; now default)'
complete -c aicx -n "__fish_aicx_using_subcommand all" -l loctree -d 'Include loctree snapshot'
complete -c aicx -n "__fish_aicx_using_subcommand all" -l force -d 'Force full extraction, ignore dedup hashes'
complete -c aicx -n "__fish_aicx_using_subcommand all" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand all" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand all" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand all" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -l agent -d 'Removed flag grammar. Present only to emit a structured migration hint instead of a bare clap error' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -l format -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -l session -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -s o -l output -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -s p -l project -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -s H -l hours -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -l max-message-chars -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -l conversation
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -l user-only
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -l include-assistant
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "codex" -d 'OpenAI Codex CLI rollouts (~/.codex/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "claude" -d 'Claude Code sessions (~/.claude/projects)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "cursor" -d 'Cursor agent transcripts (~/.cursor/projects/*/agent-transcripts)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "gemini" -d 'Gemini CLI chats (~/.gemini/tmp/<hash>/chats)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "grok" -d 'Grok CLI sessions (~/.grok)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "junie" -d 'JetBrains Junie event logs (~/.junie/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "kimi" -d 'Kimi Code CLI wire files (~/.kimi-code/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "copilot" -d 'GitHub Copilot CLI sessions (~/.copilot/session-state)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "omp" -d 'oh-my-pi / pi sessions (~/.omp/agent/sessions and ~/.pi/agent/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "agy" -d 'Antigravity CLI conversations (~/.gemini/antigravity-cli/conversations) and the IDE store (~/.gemini/antigravity/conversations)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "all" -d 'Every compatible source on this machine, in one incremental pass'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and not __fish_seen_subcommand_from codex claude cursor gemini grok junie kimi copilot omp agy all help" -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from codex" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from claude" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from cursor" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from gemini" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from grok" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from junie" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from kimi" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from copilot" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from omp" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l session -d 'Session id: source id, logical id, alias, UUID suffix (≥8 chars), or unique prefix. Resolved through the session catalog before any parse' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l file -d 'Direct source file. Builds a source handle from this path only — no catalog scan, no global AICX state. Requires `-o/--output`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -s o -l output -d 'Output file path. Required with `--file`; defaults to `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md` in session mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -s p -l project -d 'Project/repo filter, repeatable or comma-separated (OR across projects, AND with every other axis). Entries are kept when their recorded cwd belongs to one of them; an entry with no known cwd is filtered out rather than guessed. A single value also names the output\'s project identity, as before' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l max-message-chars -d 'Maximum message characters in markdown (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -s H -l hours -d 'Hours to look back inside the session view (0 = unbounded). A window on the projection, not a re-parse; absence is never a silent default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l kind -d 'Frame kind filter (repeatable / comma list): human | echo_seal | shell_action | inject | assistant_final | lineage_meta | inter_agent. `inter_agent` opens the inter-agent lane; it is never rendered as assistant and stays outside --conversation / --dialog by default' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l lineage -d 'Walk parent sessions through `session_meta.forked_from_id` (session catalog lookup, never filename guessing). Bare `--lineage` = unbounded; `--lineage=N` = at most N parents. Needs --session (catalog)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l result -d 'Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default) | head=N | full. The body stays in the substrate either way' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l user-only -d 'Only include user messages (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l agent-only -d 'Only include assistant answers (`assistant_final`). Reasoning, inter-agent traffic and lineage metadata are excluded: they are not the assistant speaking to the operator'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l user-commands -d 'Only shell commands the human submitted (e.g. Codex `<user_shell_command>`). A command quoted in prose is not an execution'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l conversation -d 'Conversation-first mode: emit denoised user/assistant transcript only'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l dialog -d 'Dialogue view: human speech (direct + delayed echo-bus / queued, with their seals) plus assistant-final answers'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l brief -d 'Distilled handoff brief (inverted pyramid, one section per segment): outcome first, then decision candidates, gates, open questions and handoff signals, each with an evidence locator into the substrate. Rendered from the agent\'s distiller lane (`GenericLane` fail-open); mixed sessions get a multi-workstream header, never averaged outcomes'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from agy" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l provider -d 'Restrict the pass to these providers (repeatable / comma list). Default: every provider the parser registry claims' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -s p -l project -d 'Project/repo filter, repeatable (OR across projects, AND with the other axes). A session whose cwd is unknown is filtered out, not guessed into the result' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -s H -l hours -d 'Hours to look back over *event* timestamps (0 = unbounded). One cutoff is captured when the command starts and every session shares it' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l kind -d 'Frame kind filter (repeatable / comma list), same vocabulary as `aicx extract <agent> --kind`' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l result -d 'Retained shell result body: none (default) | head=N | full' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l max-message-chars -d 'Maximum message characters (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -s o -l output -d 'Output root for the extracts. Defaults to `<AICX_HOME>/extracts`' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l user-only -d 'Only user messages'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l agent-only -d 'Only assistant answers (`assistant_final`)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l user-commands -d 'Only shell commands the human submitted'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l agent-commands -d 'Only tool / shell invocations the agent made'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l conversation -d 'Conversation-first rendering'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l rebuild -l force -d 'Re-materialize every selected session, ignoring the incremental state'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l dry-run -d 'Plan only: report what each source would become, write nothing'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l json -d 'Emit the run manifest as JSON on stdout instead of the human summary'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from all" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "codex" -d 'OpenAI Codex CLI rollouts (~/.codex/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "claude" -d 'Claude Code sessions (~/.claude/projects)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "cursor" -d 'Cursor agent transcripts (~/.cursor/projects/*/agent-transcripts)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "gemini" -d 'Gemini CLI chats (~/.gemini/tmp/<hash>/chats)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "grok" -d 'Grok CLI sessions (~/.grok)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "junie" -d 'JetBrains Junie event logs (~/.junie/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "kimi" -d 'Kimi Code CLI wire files (~/.kimi-code/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "copilot" -d 'GitHub Copilot CLI sessions (~/.copilot/session-state)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "omp" -d 'oh-my-pi / pi sessions (~/.omp/agent/sessions and ~/.pi/agent/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "agy" -d 'Antigravity CLI conversations (~/.gemini/antigravity-cli/conversations) and the IDE store (~/.gemini/antigravity/conversations)'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "all" -d 'Every compatible source on this machine, in one incremental pass'
complete -c aicx -n "__fish_aicx_using_subcommand extract; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -l agent -d 'Source agent for batch conversation export' -r
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -s p -l project -d 'Source cwd/project filter(s): narrows session discovery before export' -r
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -s H -l hours -d 'Hours to look back when scanning source sessions (default: 1 year)' -r
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -l out-dir -d 'Output directory. Files are written as `<out-dir>/<agent>/<sanitized-session-id>.json`. Session ids that contain characters other than `[A-Za-z0-9._-]` are sanitized; a SipHash suffix is appended to keep distinct ids from colliding after sanitization' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -l limit -d 'Maximum number of sessions to write, after deterministic session sorting' -r
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -l dry-run -d 'Preview discovery without writing; emits a JSON envelope on stdout (sessions_discovered, by_kind, by_agent, filters_applied) and a human-readable summary banner on stderr'
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand conversations" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "rebuild" -d 'Walk all source roots and rewrite `~/.aicx/catalog/sessions.jsonl`'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "refresh" -d 'Admit new or changed sessions from a bounded hot window'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "status" -d 'Compare durable catalog fingerprints to live agent sources (no write)'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "resolve" -d 'Resolve one session id from the durable catalog'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from rebuild" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from rebuild" -l json -d 'Emit JSON report to stdout'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from rebuild" -l with-chunks -d 'After rewriting the catalog, drain pending chunks through `aicx index` (lexical CURRENT) and print the remaining lag'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from rebuild" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from rebuild" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from rebuild" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from refresh" -s H -l hours -d 'Window in hours' -r
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from refresh" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from refresh" -l json -d 'Emit JSON report to stdout'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from refresh" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from refresh" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from refresh" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from status" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from status" -l json -d 'Emit JSON (`aicx.catalog.status.v1`)'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from status" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from status" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from status" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from resolve" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from resolve" -l json -d 'Emit JSON'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from resolve" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from resolve" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from resolve" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from help" -f -a "rebuild" -d 'Walk all source roots and rewrite `~/.aicx/catalog/sessions.jsonl`'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from help" -f -a "refresh" -d 'Admit new or changed sessions from a bounded hot window'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from help" -f -a "status" -d 'Compare durable catalog fingerprints to live agent sources (no write)'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from help" -f -a "resolve" -d 'Resolve one session id from the durable catalog'
complete -c aicx -n "__fish_aicx_using_subcommand catalog; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand store; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand store; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand store; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand store; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand store; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "rebuild" -d 'Walk all source roots and rewrite `~/.aicx/catalog/sessions.jsonl`'
complete -c aicx -n "__fish_aicx_using_subcommand store; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "refresh" -d 'Admit new or changed sessions from a bounded hot window'
complete -c aicx -n "__fish_aicx_using_subcommand store; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "status" -d 'Compare durable catalog fingerprints to live agent sources (no write)'
complete -c aicx -n "__fish_aicx_using_subcommand store; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "resolve" -d 'Resolve one session id from the durable catalog'
complete -c aicx -n "__fish_aicx_using_subcommand store; and not __fish_seen_subcommand_from rebuild refresh status resolve help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from rebuild" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from rebuild" -l json -d 'Emit JSON report to stdout'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from rebuild" -l with-chunks -d 'After rewriting the catalog, drain pending chunks through `aicx index` (lexical CURRENT) and print the remaining lag'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from rebuild" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from rebuild" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from rebuild" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from refresh" -s H -l hours -d 'Window in hours' -r
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from refresh" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from refresh" -l json -d 'Emit JSON report to stdout'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from refresh" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from refresh" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from refresh" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from status" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from status" -l json -d 'Emit JSON (`aicx.catalog.status.v1`)'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from status" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from status" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from status" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from resolve" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from resolve" -l json -d 'Emit JSON'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from resolve" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from resolve" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from resolve" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from help" -f -a "rebuild" -d 'Walk all source roots and rewrite `~/.aicx/catalog/sessions.jsonl`'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from help" -f -a "refresh" -d 'Admit new or changed sessions from a bounded hot window'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from help" -f -a "status" -d 'Compare durable catalog fingerprints to live agent sources (no write)'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from help" -f -a "resolve" -d 'Resolve one session id from the durable catalog'
complete -c aicx -n "__fish_aicx_using_subcommand store; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -l source -d 'Source adapter to ingest' -r -f -a "operator-md\t''
loct-context-pack\t''"
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -s p -l project -d 'Source cwd/project filter(s): narrows source discovery before repo segmentation' -r
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -s H -l hours -d 'Hours to look back when --since is omitted (default: 720 = 30 days, 0 = all time)' -r
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -l since -d 'Lower date bound (YYYY-MM-DD or YYYY_MMDD)' -r
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -l emit -d 'What to print to stdout: paths, json, none (default: none)' -r -f -a "paths\t'Print legacy archive chunk paths (one per line)'
json\t'Print JSON report (includes the compatibility `store_paths` field)'
none\t'Print nothing to stdout'"
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -l no-redact-secrets -d 'Redact secrets (tokens/keys) from outputs before writing/syncing'
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -l full-rescan -d 'Ignore the stored watermark and previously-seen hashes for this run'
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -l no-noise-filter -d 'Disable structural-noise filter'
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand ingest" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand list" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand list" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand list" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand list" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and not __fish_seen_subcommand_from protect help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand sources; and not __fish_seen_subcommand_from protect help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and not __fish_seen_subcommand_from protect help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and not __fish_seen_subcommand_from protect help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and not __fish_seen_subcommand_from protect help" -f -a "protect" -d 'Opt in to local source-root protection'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and not __fish_seen_subcommand_from protect help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from protect" -l root -d 'Source root to protect. Must be an existing directory' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from protect" -l backend -d 'Protection backend to use' -r -f -a "git-local\t''"
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from protect" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from protect" -l apply -d 'Apply the plan. Omit for a dry run'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from protect" -l initial-snapshot -d 'Create an initial local commit after git-local setup'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from protect" -l no-gitignore -d 'Do not add safe local .gitignore suggestions'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from protect" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from protect" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from protect" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from help" -f -a "protect" -d 'Opt in to local source-root protection'
complete -c aicx -n "__fish_aicx_using_subcommand sources; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and not __fish_seen_subcommand_from current list show report help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and not __fish_seen_subcommand_from current list show report help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and not __fish_seen_subcommand_from current list show report help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and not __fish_seen_subcommand_from current list show report help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and not __fish_seen_subcommand_from current list show report help" -f -a "current" -d 'Print the current agent session id for commit trailers and handoffs'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and not __fish_seen_subcommand_from current list show report help" -f -a "list" -d 'List discovered agent sessions, newest first'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and not __fish_seen_subcommand_from current list show report help" -f -a "show" -d 'Show one session\'s metadata, located by id (or a unique prefix)'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and not __fish_seen_subcommand_from current list show report help" -f -a "report" -d 'Report human requests, agent claims, supporting evidence, discrepancies and clarification questions for one session'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and not __fish_seen_subcommand_from current list show report help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from current" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from current" -s j -l json -d 'Emit JSON with source metadata instead of the bare session id'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from current" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from current" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from current" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -s p -l project -d 'Exact project filter, same shapes as search/intents/MCP: `owner/repo`, `/repo` (cross-org repo), `owner/` (org wildcard), or a unique bare `name`. Empty is a numbered miss, not silence' -r
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -l agent -d 'Filter by agent (claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy)' -r -f -a "claude\t''
codex\t''
gemini\t''
junie\t''
grok\t''
kimi\t''
cursor\t''
cursor-agent\t''
copilot\t''
copilot-cli\t''
github-copilot\t''
github-copilot-cli\t''
omp\t''
pi\t''
oh-my-pi\t''
agy\t''
antigravity\t''
antigravity-cli\t''"
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -l since -d 'Only sessions updated on/after this date (YYYY-MM-DD). Defaults to the last 30 days; pass --all to scan the full history' -r
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -l limit -d 'Max sessions to show (0 = all)' -r
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -l format -d 'Output format: table | json' -r
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -l cwd -d 'Restrict to sessions whose repo/cwd matches the current directory'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -l all -d 'Scan the full session history (slower) instead of the default last-30-days window'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -s j -l json -d 'Alias for `--format json` (plugin integration)'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from list" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from show" -l format -d 'Output format: markdown | json' -r
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from show" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from show" -s j -l json -d 'Alias for `--format json` (plugin integration)'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from show" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from show" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from show" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from report" -l agent -d 'Agent: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy. Inferred from the session id when omitted' -r
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from report" -l hours -d 'Hours to look back when locating the session (default 720)' -r
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from report" -l repo -d 'Repo root evidence is checked against (default: current directory)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from report" -l max -d 'Max clarify questions (hard-capped at 5)' -r
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from report" -l format -d 'Output format: markdown | json' -r
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from report" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from report" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from report" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from report" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from help" -f -a "current" -d 'Print the current agent session id for commit trailers and handoffs'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from help" -f -a "list" -d 'List discovered agent sessions, newest first'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from help" -f -a "show" -d 'Show one session\'s metadata, located by id (or a unique prefix)'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from help" -f -a "report" -d 'Report human requests, agent claims, supporting evidence, discrepancies and clarification questions for one session'
complete -c aicx -n "__fish_aicx_using_subcommand sessions; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and not __fish_seen_subcommand_from extract help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand claims; and not __fish_seen_subcommand_from extract help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and not __fish_seen_subcommand_from extract help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and not __fish_seen_subcommand_from extract help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and not __fish_seen_subcommand_from extract help" -f -a "extract" -d 'Extract unverified claims from a session\'s conversation'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and not __fish_seen_subcommand_from extract help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from extract" -l session -d 'Session id (or unique prefix)' -r
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from extract" -l agent -d 'Agent: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy. Inferred from the session id when omitted' -r
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from extract" -l hours -d 'Hours to look back when locating the session (default 720)' -r
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from extract" -l format -d 'Output format: json | summary' -r
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from extract" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from extract" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from extract" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from extract" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from help" -f -a "extract" -d 'Extract unverified claims from a session\'s conversation'
complete -c aicx -n "__fish_aicx_using_subcommand claims; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand results; and not __fish_seen_subcommand_from collect help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand results; and not __fish_seen_subcommand_from collect help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand results; and not __fish_seen_subcommand_from collect help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand results; and not __fish_seen_subcommand_from collect help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand results; and not __fish_seen_subcommand_from collect help" -f -a "collect" -d 'Collect repo evidence (artifact existence) for a session\'s claims and fold it into verification statuses'
complete -c aicx -n "__fish_aicx_using_subcommand results; and not __fish_seen_subcommand_from collect help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from collect" -l session -d 'Session id (or unique prefix)' -r
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from collect" -l agent -d 'Agent: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy. Inferred from the session id when omitted' -r
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from collect" -l hours -d 'Hours to look back when locating the session (default 720)' -r
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from collect" -l repo -d 'Repo root evidence is checked against (default: current directory)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from collect" -l format -d 'Output format: json | summary' -r
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from collect" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from collect" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from collect" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from collect" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from help" -f -a "collect" -d 'Collect repo evidence (artifact existence) for a session\'s claims and fold it into verification statuses'
complete -c aicx -n "__fish_aicx_using_subcommand results; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -l session -d 'Session id (or unique prefix)' -r
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -l agent -d 'Agent: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy. Inferred from the session id when omitted' -r
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -l hours -d 'Hours to look back when locating the session (default 720)' -r
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -l repo -d 'Repo root evidence is checked against (default: current directory)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -l max -d 'Max questions (hard-capped at 5)' -r
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -l format -d 'Output format: markdown | json' -r
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand clarify" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand wizard" -l view -d 'Open a specific screen: corpus | doctor | intents | rebuild | search' -r
complete -c aicx -n "__fish_aicx_using_subcommand wizard" -l query -d 'Initial search query when `--view search` (or global prefill for Search)' -r
complete -c aicx -n "__fish_aicx_using_subcommand wizard" -s p -l project -d 'Optional project filter for Search/Intents entry (exact, fail-closed)' -r
complete -c aicx -n "__fish_aicx_using_subcommand wizard" -s a -l agent -d 'Optional agent filter for Search/Intents entry' -r
complete -c aicx -n "__fish_aicx_using_subcommand wizard" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand wizard" -l smoke-test -d 'Render one frame and exit; used by automated smoke tests'
complete -c aicx -n "__fish_aicx_using_subcommand wizard" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand wizard" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand wizard" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand refs" -s H -l hours -d 'Hours to look back (filter by canonical chunk date)' -r
complete -c aicx -n "__fish_aicx_using_subcommand refs" -s p -l project -d 'Strict project filter: `owner/repo`, `/repo` (cross-org repo name), `owner/` (org wildcard), or a unique exact `name`. Substring matching is intentionally disabled — `-p olive` no longer leaks into `olive-portal`/`olive-datasets`' -r
complete -c aicx -n "__fish_aicx_using_subcommand refs" -l emit -d 'What to print to stdout: summary, paths (default: summary)' -r -f -a "summary\t'Print a compact per-project summary'
paths\t'Print raw file paths (one per line)'"
complete -c aicx -n "__fish_aicx_using_subcommand refs" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand refs" -s s -l summary -d 'Legacy alias for `--emit summary`'
complete -c aicx -n "__fish_aicx_using_subcommand refs" -l strict -d 'Filter out low-signal noise (<15 lines, task-notifications only)'
complete -c aicx -n "__fish_aicx_using_subcommand refs" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand refs" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand refs" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand state" -s p -l project -d 'Project filter (applies to --info as well as --reset). Supports the standard shapes: `-p owner/repo`, `-p owner/`, `-p /repo`, or a bare `-p name` that must resolve uniquely' -r
complete -c aicx -n "__fish_aicx_using_subcommand state" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand state" -l reset -d 'Reset all dedup hashes'
complete -c aicx -n "__fish_aicx_using_subcommand state" -l info -d 'Show state info/statistics'
complete -c aicx -n "__fish_aicx_using_subcommand state" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand state" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand state" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l aicx-home -d 'AICX home directory (default: ~/.aicx)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -s p -l project -d 'Exact project scope. A bare repository name must resolve uniquely' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -s H -l hours -d 'Narrow the dashboard dataset to the last N hours (omit for all time)' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -s o -l output -d 'Output HTML path (default: ~/.aicx/aicx-dashboard.html)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l host -d 'Bind host IP address (default: 127.0.0.1, server mode only)' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l port -d 'Bind TCP port (default: 9478, server mode only)' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l allow-cors-origins -d 'CORS origin policy for server mode: `local` (default), `tailscale`, `all`, or an explicit URL' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l auth-token -d 'Optional explicit auth token (overrides env / file / generated). Server mode only' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l require-auth -d 'Bearer auth on dashboard `/api/*` is always enforced (default: true). Setting it to false was retired in 0.17.1 and is ignored with a warning' -r -f -a "true\t''
false\t''"
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l title -d 'Document title' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l preview-chars -d 'Max osnowa characters per record (0 = no truncation). Default is the shared result preview' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l serve -d 'Run the live local HTTP dashboard instead of generating a static HTML file'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l generate-html -d 'Generate a standalone HTML file (default mode when no mode flag is passed)'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l no-open -d 'Suppress automatic browser open on startup (server mode only)'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l bg -d 'Detach the dashboard server into the background (`--serve` implies `--no-open`)'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l allow-no-origin -d 'Allow mutating dashboard API calls without Origin or Referer (tooling escape hatch)'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l artifacts-root -d 'Vibecrafted artifact root (default: ~/.vibecrafted/artifacts)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l org -d 'Artifact organization bucket' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l repo -d 'Repository bucket (defaults to the current directory name)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l workflow -d 'Workflow filter (matches workflow label, skill code, run/prompt IDs, lane, and title)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l date-from -d 'Inclusive start date (YYYY-MM-DD or YYYY_MMDD)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l date-to -d 'Inclusive end date (YYYY-MM-DD or YYYY_MMDD)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports" -s o -l output -d 'Output HTML path (default: ~/.aicx/aicx-reports.html)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l bundle-output -d 'Optional JSON bundle output path for later import/merge' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l title -d 'Document title' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l preview-chars -d 'Max preview characters per record (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l force -d 'Overwrite existing HTML/bundle outputs. Without this flag, the command refuses to clobber a pre-existing file at either output path'
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l deterministic -d 'Derive `generated_at` from the latest record timestamp instead of `Utc::now()`. Also enabled via `AICX_REPORTS_DETERMINISTIC=1` env var'
complete -c aicx -n "__fish_aicx_using_subcommand reports" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand reports" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand reports" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and not __fish_seen_subcommand_from audit repair validate-cards help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and not __fish_seen_subcommand_from audit repair validate-cards help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and not __fish_seen_subcommand_from audit repair validate-cards help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and not __fish_seen_subcommand_from audit repair validate-cards help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and not __fish_seen_subcommand_from audit repair validate-cards help" -f -a "audit" -d 'Audit derived markdown corpora for Claude signature/thinking leakage and tool JSON noise'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and not __fish_seen_subcommand_from audit repair validate-cards help" -f -a "repair" -d 'Repair derived markdown without inventing or summarizing semantic content'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and not __fish_seen_subcommand_from audit repair validate-cards help" -f -a "validate-cards" -d 'Validate card schema v1/v2 sidecars, headers, hashes, and signal parity'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and not __fish_seen_subcommand_from audit repair validate-cards help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from audit" -l root -d 'Corpus root(s) to scan. Defaults to $HOME/.aicx, $HOME/.ai-contexters, and optional $HOME/.xcia' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from audit" -l emit -d 'Output format: text or json' -r -f -a "text\t'Print a readable text report'
json\t'Print compact JSON'"
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from audit" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from audit" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from audit" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from audit" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -l root -d 'Corpus root(s) to scan. Defaults to $HOME/.aicx, $HOME/.ai-contexters, and optional $HOME/.xcia' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -l manifest -d 'Write the repair manifest to an explicit path, including dry-run previews' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -l emit -d 'Output format: text or json' -r -f -a "text\t'Print a readable text report'
json\t'Print compact JSON'"
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -l dry-run -d 'Scan and report changes without modifying files. This is the default when --apply is omitted'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -l apply -d 'Apply deterministic markdown repairs'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -l backup -d 'Write backups before applying repairs'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from repair" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from validate-cards" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from validate-cards" -l strict -d 'Exit non-zero when hard validation errors are present'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from validate-cards" -l json -d 'Emit compact JSON instead of readable text'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from validate-cards" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from validate-cards" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from validate-cards" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from help" -f -a "audit" -d 'Audit derived markdown corpora for Claude signature/thinking leakage and tool JSON noise'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from help" -f -a "repair" -d 'Repair derived markdown without inventing or summarizing semantic content'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from help" -f -a "validate-cards" -d 'Validate card schema v1/v2 sidecars, headers, hashes, and signal parity'
complete -c aicx -n "__fish_aicx_using_subcommand corpus; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l artifacts-root -d 'Vibecrafted artifact root (default: ~/.vibecrafted/artifacts)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l org -d 'Artifact organization bucket' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l repo -d 'Repository bucket (defaults to the current directory name)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l workflow -d 'Workflow filter (matches workflow label, skill code, run/prompt IDs, lane, and title)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l date-from -d 'Inclusive start date (YYYY-MM-DD or YYYY_MMDD)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l date-to -d 'Inclusive end date (YYYY-MM-DD or YYYY_MMDD)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -s o -l output -d 'Output HTML path (default: ~/.aicx/aicx-reports.html)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l bundle-output -d 'Optional JSON bundle output path for later import/merge' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l title -d 'Document title' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l preview-chars -d 'Max preview characters per record (0 = no truncation)' -r
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l force -d 'Overwrite existing HTML/bundle outputs. Without this flag, the command refuses to clobber a pre-existing file at either output path'
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l deterministic -d 'Derive `generated_at` from the latest record timestamp instead of `Utc::now()`. Also enabled via `AICX_REPORTS_DETERMINISTIC=1` env var'
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand reports-extractor" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -l aicx-home -d 'AICX home directory (default: ~/.aicx)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -l host -d 'Bind host IP address (loopback only; example: 127.0.0.1)' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -l port -d 'Bind TCP port' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -l artifact -d 'Legacy compatibility path retained for status surfaces; not written in server mode' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -l title -d 'Document title' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -l preview-chars -d 'Max osnowa characters per record (0 = no truncation). Default is the shared result preview' -r
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -l no-open -d 'Suppress automatic browser open on startup'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand dashboard-serve" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand utterances" -s p -l project -d 'Catalog project filters. Omit to scan all projects. Repeated `-p` flags or a comma list (`-p a,b`) form a union' -r
complete -c aicx -n "__fish_aicx_using_subcommand utterances" -s H -l hours -d 'Hours to look back when `--since` is omitted (default: 720 = 30 days, 0 = all time)' -r
complete -c aicx -n "__fish_aicx_using_subcommand utterances" -l since -d 'Inclusive window start, YYYY-MM-DD UTC. Overrides `--hours`' -r
complete -c aicx -n "__fish_aicx_using_subcommand utterances" -l until -d 'Inclusive window end, YYYY-MM-DD UTC. Omit to end at now' -r
complete -c aicx -n "__fish_aicx_using_subcommand utterances" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand utterances" -s j -l json -d 'Emit JSON with coverage counters, including when settlement refuses'
complete -c aicx -n "__fish_aicx_using_subcommand utterances" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand utterances" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand utterances" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -s p -l project -d 'Catalog project filters. Omit to scan all projects. Repeated `-p` flags or comma list (`-p a,b`) form a union' -r
complete -c aicx -n "__fish_aicx_using_subcommand intents" -s H -l hours -d 'Hours to look back (default: 720 = 30 days)' -r
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l limit -d 'Maximum number of results to return. Default is command-specific: search/steer 10, tail 20, intents unlimited (full roadmap)' -r
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l sort -d 'Sort order applied after filtering. Default: command-specific' -r -f -a "newest\t''
oldest\t''
score\t''"
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l score -d 'Minimum score threshold (0-100; semantic match confidence)' -r
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l agent -d 'Agent name filter: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy | codescribe' -r
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l since -d 'Lower date bound: YYYY-MM-DD or relative (e.g., 2026-04-23..)' -r
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l until -d 'Upper date bound: YYYY-MM-DD' -r
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l frame-kind -d 'Frame channel filter: user_msg | agent_reply | internal_thought | tool_call' -r -f -a "user_msg\t''
agent_reply\t''
internal_thought\t''
tool_call\t''"
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l unresolved-mode -d 'Mode for filtering unresolved entries: session (default) or intent' -r -f -a "session\t''
intent\t''"
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l emit -d 'Output format: markdown or json (json includes oracle_status)' -r -f -a "markdown\t''
json\t''"
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l min-confidence -d 'Minimum confidence threshold (1..5) to keep (overrides --strict if both specified)' -r
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l kind -d 'Filter by kind: decision, intent, outcome, task' -r -f -a "decision\t''
intent\t''
outcome\t''
task\t''"
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l unresolved -d 'Return only intent entries without a matching outcome'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l collapse-session -d 'Collapse multiple intents from the same session into one entry'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l strict -d 'Only show high-confidence intents'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l live -d 'Force the live source-root scan regardless of the window size. (Windows of ≤ 48h scan live sources automatically.)'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l no-live -d 'Disable the automatic live scan for hot (≤ 48h) windows'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l full-rescan -d 'Parse every selected catalog source instead of deferring legacy scope holes. Expensive; parser safety bounds still apply'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l full -d 'Print the whole osnowa. Default keeps the shared 3000-character preview'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand intents" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and not __fish_seen_subcommand_from show write help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and not __fish_seen_subcommand_from show write help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and not __fish_seen_subcommand_from show write help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and not __fish_seen_subcommand_from show write help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and not __fish_seen_subcommand_from show write help" -f -a "show" -d 'Render the continuity pack to stdout'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and not __fish_seen_subcommand_from show write help" -f -a "write" -d 'Write or append the continuity pack/handoff/summary to a file (append-only, deduplicated)'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and not __fish_seen_subcommand_from show write help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -s p -l project -d 'Catalog project filters (union). Fail-closed identity: bare or unknown names error with candidates instead of returning silence' -r
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -s H -l hours -d 'Window in hours' -r
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -l until -d 'Inclusive UTC window end (RFC3339); defaults to the current time' -r
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -l for -d 'Output mode (`pack`, `inject`, `handoff`, `summary`)' -r -f -a "pack\t'Full continuity pack (default)'
inject\t'Prompt-inject bounded continuity pack (~6k tokens)'
handoff\t'Structured handoff document with explicit pack-write and event timestamps'
summary\t'Condensed executive continuity summary with explicit timestamps'"
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -l as -d 'Target agent/session/addressee selectors (repeatable or comma-separated): Codescribe bus addressee names (`--as Andrzej`), session IDs or prefixes (`--as fa550df1`), `<agent>/<session_id>` (`--as agy/fa550df1`), or provider names (`--as agy`)' -r
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -l for-inject -d 'Bound the output to a prompt-inject budget (~6k tokens)'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -l no-refresh -d 'Skip the bounded catalog hot refresh performed before rendering'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -l distill-mixed -l distill_mixed -d 'Distill mixed-workstream sessions into the pack instead of withholding them (and refusing a window of only such work). The pack states that it did'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from show" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -s p -l project -d 'Catalog project filters (union)' -r
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -s H -l hours -d 'Window in hours' -r
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -l until -d 'Inclusive UTC window end (RFC3339); defaults to the current time' -r
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -l for -d 'Output mode (`pack`, `inject`, `handoff`, `summary`)' -r -f -a "pack\t'Full continuity pack (default)'
inject\t'Prompt-inject bounded continuity pack (~6k tokens)'
handoff\t'Structured handoff document with explicit pack-write and event timestamps'
summary\t'Condensed executive continuity summary with explicit timestamps'"
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -s o -l output -d 'Output path' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -l as -d 'Target agent/session/addressee selectors (repeatable or comma-separated): Codescribe bus addressee names (`--as Andrzej`), session IDs or prefixes (`--as fa550df1`), `<agent>/<session_id>` (`--as agy/fa550df1`), or provider names (`--as agy`)' -r
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -l for-inject -d 'Bound the output to a prompt-inject budget (~6k tokens)'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -l no-refresh -d 'Skip the bounded catalog hot refresh performed before rendering'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -l distill-mixed -l distill_mixed -d 'Distill mixed-workstream sessions into the pack instead of withholding them (and refusing a window of only such work). The pack states that it did'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from write" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from help" -f -a "show" -d 'Render the continuity pack to stdout'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from help" -f -a "write" -d 'Write or append the continuity pack/handoff/summary to a file (append-only, deduplicated)'
complete -c aicx -n "__fish_aicx_using_subcommand continuity; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand tail" -s p -l project -d 'Catalog project filters. Omit to scan all projects. Repeated `-p` flags or comma list (`-p a,b`) form a union' -r
complete -c aicx -n "__fish_aicx_using_subcommand tail" -s H -l hours -d 'Hours to look back (default: 48)' -r
complete -c aicx -n "__fish_aicx_using_subcommand tail" -s k -l kind -d 'Filter by kind: decision, intent, outcome, task' -r
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l limit -d 'Maximum number of results to return. Default is command-specific: search/steer 10, tail 20, intents unlimited (full roadmap)' -r
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l sort -d 'Sort order applied after filtering. Default: command-specific' -r -f -a "newest\t''
oldest\t''
score\t''"
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l score -d 'Minimum score threshold (0-100; semantic match confidence)' -r
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l agent -d 'Agent name filter: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy | codescribe' -r
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l since -d 'Lower date bound: YYYY-MM-DD or relative (e.g., 2026-04-23..)' -r
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l until -d 'Upper date bound: YYYY-MM-DD' -r
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l frame-kind -d 'Frame channel filter: user_msg | agent_reply | internal_thought | tool_call' -r -f -a "user_msg\t''
agent_reply\t''
internal_thought\t''
tool_call\t''"
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l follow -d 'Subscribe to filesystem events and stream new entries'
complete -c aicx -n "__fish_aicx_using_subcommand tail" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand tail" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand tail" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l transport -d 'Transport: stdio (default) or http. Legacy alias: sse' -r -f -a "stdio\t''
http\t''"
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l host -d 'Bind address for streamable HTTP transport (default: 127.0.0.1)' -r
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l port -d 'Port for streamable HTTP transport (default: 8044)' -r
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l allowed-host -d 'Allowed HTTP Host header for streamable HTTP clients. Repeat for remote hostnames/IPs' -r
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l auth-token -d 'Optional explicit auth token (overrides env / file / generated). HTTP transport only' -r
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l require-auth -d 'Bearer auth on HTTP transport is always enforced (default: true). The opt-out was retired in 0.17.1 and is ignored with a warning' -r -f -a "true\t''
false\t''"
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l refresh-interval-seconds -d 'Accepted for compatibility; ignored unless `--experimental-auto-refresh` is set' -r
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l allow-any-host -d 'Disable HTTP Host header validation. Not recommended outside trusted networks'
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l no-require-auth -d 'Retired in 0.17.1 and ignored: Bearer auth is always enforced'
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l experimental-auto-refresh -d 'Explicitly opt in to the legacy embedded HTTP catalog/index writer'
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l no-auto-refresh -d 'Deprecated compatibility flag: auto-refresh is already disabled by default'
complete -c aicx -n "__fish_aicx_using_subcommand serve" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand serve" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand serve" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand init" -s p -l project -d 'Project name override' -r
complete -c aicx -n "__fish_aicx_using_subcommand init" -s a -l agent -d 'Agent override: claude or codex' -r
complete -c aicx -n "__fish_aicx_using_subcommand init" -l model -d 'Model override (optional; if omitted uses agent default)' -r
complete -c aicx -n "__fish_aicx_using_subcommand init" -s H -l hours -d 'Hours to look back for context (default: 4800)' -r
complete -c aicx -n "__fish_aicx_using_subcommand init" -l max-lines -d 'Maximum lines per context section in the prompt' -r
complete -c aicx -n "__fish_aicx_using_subcommand init" -l action -d 'Action focus appended to the prompt' -r
complete -c aicx -n "__fish_aicx_using_subcommand init" -l agent-prompt -d 'Additional agent prompt appended after core rules (verbatim)' -r
complete -c aicx -n "__fish_aicx_using_subcommand init" -l agent-prompt-file -d 'Read additional agent prompt from a file (verbatim)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand init" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand init" -l user-only -d 'Only include user messages in context (exclude assistant + reasoning)'
complete -c aicx -n "__fish_aicx_using_subcommand init" -l include-assistant -d 'Include assistant messages (legacy flag; now default)'
complete -c aicx -n "__fish_aicx_using_subcommand init" -l no-run -d 'Build context/prompt only, do not run an agent'
complete -c aicx -n "__fish_aicx_using_subcommand init" -l no-confirm -d 'Skip "Run? (y)es / (n)o" confirmation'
complete -c aicx -n "__fish_aicx_using_subcommand init" -l no-gitignore -d 'Do not auto-modify `.gitignore`'
complete -c aicx -n "__fish_aicx_using_subcommand init" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand init" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand init" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand search" -s p -l project -d 'Project filter. Omit to search every project' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -s H -l hours -d 'Hours to look back (0 = all time)' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -s d -l date -d 'Filter by date: single day (2026-03-28), range (2026-03-20..2026-03-28), or open-ended (2026-03-20.. or ..2026-03-28)' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l limit -d 'Maximum number of results to return. Default is command-specific: search/steer 10, tail 20, intents unlimited (full roadmap)' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l sort -d 'Sort order applied after filtering. Default: command-specific' -r -f -a "newest\t''
oldest\t''
score\t''"
complete -c aicx -n "__fish_aicx_using_subcommand search" -l score -d 'Minimum score threshold (0-100; semantic match confidence)' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l agent -d 'Agent name filter: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy | codescribe' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l since -d 'Lower date bound: YYYY-MM-DD or relative (e.g., 2026-04-23..)' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l until -d 'Upper date bound: YYYY-MM-DD' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l frame-kind -d 'Frame channel filter: user_msg | agent_reply | internal_thought | tool_call' -r -f -a "user_msg\t''
agent_reply\t''
internal_thought\t''
tool_call\t''"
complete -c aicx -n "__fish_aicx_using_subcommand search" -l kind -d 'Filter by indexed document kind: conversations, plans, reports, other — or a distilled card.v3 axis: `decision` (documents whose session distilled at least one decision candidate)' -r -f -a "conversations\t''
conversation\t''
plans\t''
plan\t''
reports\t''
report\t''
other\t''
decision\t''
decisions\t''"
complete -c aicx -n "__fish_aicx_using_subcommand search" -l session -d 'Search passages inside one catalog session instead of ranking sessions' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l context -d 'Context lines before and after each passage match (default: 2)' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l result -d 'Shell result body on tool_call hits: none (stub `$ cmd [N lines, sha256:…]`, default) | head=N | full' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l lineage -d 'Accepted for grammar parity with `extract`; hits are chunks, so the parent walk is reported as not applied here' -r
complete -c aicx -n "__fish_aicx_using_subcommand search" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand search" -l literal -d 'Match an exact, identifier-boundary substring inside --session'
complete -c aicx -n "__fish_aicx_using_subcommand search" -l no-semantic -d 'Force lexical-only retrieval from the published CURRENT index'
complete -c aicx -n "__fish_aicx_using_subcommand search" -l evidence -d 'Return an evidence packet: semantic candidates re-ranked by answer/support signals, with source sections and diagnostics'
complete -c aicx -n "__fish_aicx_using_subcommand search" -s j -l json -d 'Emit compact JSON instead of plain text'
complete -c aicx -n "__fish_aicx_using_subcommand search" -l legacy-dense -d 'Use legacy NDJSON reader for dense vector search instead of versioned mmap'
complete -c aicx -n "__fish_aicx_using_subcommand search" -l deep -d 'Explicitly request dense re-ranking. Ordinary search selects it automatically when available'
complete -c aicx -n "__fish_aicx_using_subcommand search" -l rerank -d 'Rerank published candidates with the configured cross-encoder'
complete -c aicx -n "__fish_aicx_using_subcommand search" -l decide -d 'Assess evidence with the configured decision model'
complete -c aicx -n "__fish_aicx_using_subcommand search" -l dialog -d 'Dialogue view of hits: delayed human speech (echo-bus / queue) rendered as speech, with its seals'
complete -c aicx -n "__fish_aicx_using_subcommand search" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand search" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand search" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and not __fish_seen_subcommand_from search-quality help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand eval; and not __fish_seen_subcommand_from search-quality help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and not __fish_seen_subcommand_from search-quality help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and not __fish_seen_subcommand_from search-quality help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and not __fish_seen_subcommand_from search-quality help" -f -a "search-quality" -d 'Run/list the operator search quality seed matrix'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and not __fish_seen_subcommand_from search-quality help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -l case -d 'Only evaluate selected case ids. Repeat or pass comma-separated values' -r
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -l top -d 'Number of evidence hits inspected per case' -r
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -l limit -d 'Search limit passed to `aicx search --evidence`' -r
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -l seed -d 'Load a custom search-quality seed TOML. Defaults to the embedded curated seed' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -l aicx-bin -d 'Override the aicx binary used by --run' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -l run -d 'Execute the matrix against the active AICX runtime. Omit to only list cases'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -s j -l json -d 'Emit JSON instead of plain text'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -l strict -d 'Exit non-zero when any case fails. Useful for CI or local gates'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from search-quality" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from help" -f -a "search-quality" -d 'Run/list the operator search quality seed matrix'
complete -c aicx -n "__fish_aicx_using_subcommand eval; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -s p -l project -d 'Project filter for `--dry-run` inspection only. Persistent indexing always publishes the global `_all` catalog; `search -p` filters it' -r
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -l sample -d 'Retired compatibility flag; source indexing always scans the selected catalog' -r
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -l dry-run -d 'Preview only. Omit this flag to materialize the persistent lexical CURRENT used by `aicx search`. Incompatible with `--semantic`' -r -f -a "true\t''
false\t''"
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -s j -l json -d 'Emit JSON stats instead of plain text'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -l full-rescan -d 'Ignore the source fingerprint and rebuild the selected lexical generation from every cataloged source'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -l cache-extracts -d 'Compatibility no-op: extracts and the reuse ledger are always written now, so a second `aicx index` re-parses only changed sessions. Accepted so wizard and scripts keep working'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -l semantic -d 'Start semantic passage indexing or change its embedder. Later ordinary index runs maintain the published passages with the same embedder'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -f -a "status" -d 'Show freshness and pending-corpus status for the semantic index'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -f -a "derive" -d 'Derive project-scoped semantic buckets from the existing `_all` index without re-embedding'
complete -c aicx -n "__fish_aicx_using_subcommand index; and not __fish_seen_subcommand_from status derive help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from status" -s p -l project -d 'Strict project filter, repeatable. Same shapes as `aicx index`: `-p owner/repo`   strict `<owner>/<repo>` slug match `-p owner/`       all repos under that owner (org wildcard) `-p /repo`        same repo name across every owner `-p name`         name matches an owner OR a repo (cross-org)' -r
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from status" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from status" -s j -l json -d 'Emit JSON status instead of plain text'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from status" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from status" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from status" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from derive" -s p -l project -d 'Strict project filter, repeatable. Omit only with --all-projects' -r
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from derive" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from derive" -l all-projects -d 'Derive buckets for every project present in the existing `_all` index'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from derive" -s j -l json -d 'Emit JSON report instead of plain text'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from derive" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from derive" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from derive" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from help" -f -a "status" -d 'Show freshness and pending-corpus status for the semantic index'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from help" -f -a "derive" -d 'Derive project-scoped semantic buckets from the existing `_all` index without re-embedding'
complete -c aicx -n "__fish_aicx_using_subcommand index; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand maintain" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand maintain" -l scheduled -d 'Quiet scheduler mode: no progress output, one summary line. A permission denial (macOS TCC) prints one actionable line and exits 78'
complete -c aicx -n "__fish_aicx_using_subcommand maintain" -s j -l json -d 'Emit the maintenance report as JSON on stdout'
complete -c aicx -n "__fish_aicx_using_subcommand maintain" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand maintain" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand maintain" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand config; and not __fish_seen_subcommand_from init show inspect help" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand config; and not __fish_seen_subcommand_from init show inspect help" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand config; and not __fish_seen_subcommand_from init show inspect help" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand config; and not __fish_seen_subcommand_from init show inspect help" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand config; and not __fish_seen_subcommand_from init show inspect help" -f -a "init" -d 'Write a default `~/.aicx/config.toml` with cloud-embedder pre-selected. Bails if the file exists unless `--force`'
complete -c aicx -n "__fish_aicx_using_subcommand config; and not __fish_seen_subcommand_from init show inspect help" -f -a "show" -d 'Display the resolved embedder configuration after merging env, `embedder.toml`, `config.toml`, and built-in defaults'
complete -c aicx -n "__fish_aicx_using_subcommand config; and not __fish_seen_subcommand_from init show inspect help" -f -a "inspect" -d 'Inspect the exact running binary, install shadows, config, MCP target, embedder identity, and published index generation without changing them'
complete -c aicx -n "__fish_aicx_using_subcommand config; and not __fish_seen_subcommand_from init show inspect help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from init" -l path -d 'Write to a custom path instead of `~/.aicx/config.toml`. Useful for shared / repo-local config snapshots' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from init" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from init" -l force -d 'Overwrite the existing config file if present'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from init" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from init" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from init" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from show" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from show" -s j -l json -d 'Emit JSON instead of human-readable text'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from show" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from show" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from show" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from inspect" -l mcp-config -d 'Inspect an external MCP client/mux config for its configured AICX target. Repeat for multiple clients. Files are read only and never rewritten' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from inspect" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from inspect" -s j -l json -d 'Emit the stable machine-readable inspection contract'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from inspect" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from inspect" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from inspect" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from help" -f -a "init" -d 'Write a default `~/.aicx/config.toml` with cloud-embedder pre-selected. Bails if the file exists unless `--force`'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from help" -f -a "show" -d 'Display the resolved embedder configuration after merging env, `embedder.toml`, `config.toml`, and built-in defaults'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from help" -f -a "inspect" -d 'Inspect the exact running binary, install shadows, config, MCP target, embedder identity, and published index generation without changing them'
complete -c aicx -n "__fish_aicx_using_subcommand config; and __fish_seen_subcommand_from help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand read" -l max-chars -d 'Truncate chunk content to this many UTF-8 characters' -r
complete -c aicx -n "__fish_aicx_using_subcommand read" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand read" -s j -l json -d 'Emit compact JSON instead of readable text'
complete -c aicx -n "__fish_aicx_using_subcommand read" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand read" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand read" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand open" -l max-chars -d 'Truncate chunk content to this many UTF-8 characters' -r
complete -c aicx -n "__fish_aicx_using_subcommand open" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand open" -s j -l json -d 'Emit compact JSON instead of readable text'
complete -c aicx -n "__fish_aicx_using_subcommand open" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand open" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand open" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l run-id -d 'Filter by run_id (exact match)' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l prompt-id -d 'Filter by prompt_id (exact match)' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -s k -l kind -d 'Filter by kind: conversations, plans, reports, other' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -s p -l project -d 'Catalog project filters. Omit to search all projects. Repeated `-p` flags or comma list (`-p a,b`) form a union' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -s d -l date -d 'Filter by date: single day (2026-03-28), range (2026-03-20..2026-03-28), or open-ended (2026-03-20.. or ..2026-03-28)' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l limit -d 'Maximum number of results to return. Default is command-specific: search/steer 10, tail 20, intents unlimited (full roadmap)' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l sort -d 'Sort order applied after filtering. Default: command-specific' -r -f -a "newest\t''
oldest\t''
score\t''"
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l score -d 'Minimum score threshold (0-100; semantic match confidence)' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l agent -d 'Agent name filter: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy | codescribe' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l since -d 'Lower date bound: YYYY-MM-DD or relative (e.g., 2026-04-23..)' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l until -d 'Upper date bound: YYYY-MM-DD' -r
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l frame-kind -d 'Frame channel filter: user_msg | agent_reply | internal_thought | tool_call' -r -f -a "user_msg\t''
agent_reply\t''
internal_thought\t''
tool_call\t''"
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand steer" -s j -l json -d 'Emit compact JSON with oracle_status instead of readable text'
complete -c aicx -n "__fish_aicx_using_subcommand steer" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand steer" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand steer" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -l legacy-root -d 'Override legacy input archive root (default: ~/.ai-contexters)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -l aicx-home -d 'Override AICX home (default: ~/.aicx)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -l cards-v2 -d 'Upgrade legacy archive cards v1 -> v2 in place (sidecar schema/honesty fields, bracket header -> YAML frontmatter; body bytes never change). Optional ROOT overrides the walked directory (default: legacy archive dir). Dry-run by default; pass --apply to write' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -l dry-run -d 'Dry run: show what would be moved without modifying files'
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -l no-intent-schema -d 'Skip post-migration intent schema scan on the legacy archive'
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -l apply -d 'Write the cards-v2 migration (without it, --cards-v2 is a dry run)'
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand migrate" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand migrate-intent-schema" -s p -l project -d 'Strict project filter: `owner/repo`, `/repo` (cross-org repo name), `owner/` (org wildcard), or a unique exact `name`. Omit to scan the whole legacy archive. Substring matching is intentionally disabled' -r
complete -c aicx -n "__fish_aicx_using_subcommand migrate-intent-schema" -l aicx-home -d 'Override AICX home (default: ~/.aicx)' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand migrate-intent-schema" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand migrate-intent-schema" -l dry-run -d 'Dry run: show classification counts without writing sidecars'
complete -c aicx -n "__fish_aicx_using_subcommand migrate-intent-schema" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand migrate-intent-schema" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand migrate-intent-schema" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l restore-quarantine -d 'Restore files from a quarantine manifest slug' -r
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l format -d 'Output format: text (default), json' -r
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l clean-retired-steer -d 'Remove obsolete steer-only artifacts. This never mutates or rebuilds CURRENT; use `aicx index` for the canonical retrieval generation'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l fix-buckets -d 'Move suspicious top-level corpus buckets to $HOME/.aicx/quarantine/. Buckets that are merely CamelCase (legitimate GitHub orgs like `LibraxisAI`, `Vetcoders`, `Loctree`, `Sampleorg`) are canonicalized in place to lowercase instead of quarantined, merging into existing lowercase buckets if present'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l dry-run -d 'With --fix-buckets, preview the planned canonicalize/quarantine actions without modifying the filesystem. Output entries are prefixed with `[dry-run]`. Use this before running `--fix-buckets` against a large legacy archive to verify the classification before commit'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l rebuild-sidecars -d 'Emit a reviewable bash script for missing sidecar backfill'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l prune-empty-bodies -d 'Emit a reviewable bash script for moving empty-body chunks to quarantine'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l migrate-identities -d 'Plan the one-time project-identity migration: persisted index.json key casing → GitHub nameWithOwner canon (lowercase, the fresh-derivation form), legacy `store/` directory normalization, historical-card alias map (annotate-only, cards never rewritten), and a typo-twin bucket report. Dry-run by default — writes migration/identity-manifest.json + identity-report.md with zero archive mutation; add --apply to execute the planned renames'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l apply -d 'With --prune-empty-bodies, move empty-body chunks into recoverable quarantine. With --migrate-identities, execute the planned identity renames. Refuses to combine with --dry-run: on a archive-mutating surface the preview flag must always win, so the ambiguous combination is a parse error'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -s y -l yes -d 'Assume yes on doctor cleanup prompts'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l repair-runtime -d 'Repair the macOS background runtime in one pass: preserve the existing MCP bind configuration, point launchd at the public AICX launcher, disable in-process refresh, reload the service, and install the short-lived catalog/index scheduler (every 8640s)'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l force -d 'Skip dry-run preview and prompts; intended for CI cleanup runs'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l check-dedup -d 'Report duplicate content_sha256 groups across legacy archive and context-corpus'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -s v -l verbose -d 'Print recommendations for green checks too'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l smoke -d 'Run actual real HTTP POST / embedder tests instead of skipping them. Doctor stays fast and cheap by default; this flag exercises the AI provider'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l deep -d 'Run the full forensic pass: recursive legacy archive scans, semantic-index reconciliation, and payload-level checks. Emits progress phases with heartbeats and an explicit estimated scope; Ctrl-C cancels cleanly between operations. Without this flag (and without fix / full-scan flags, which imply it) doctor answers from the bounded fast health pass — metadata, leases, manifests, and sampled invariants only; anything it cannot prove is reported as `unknown`, never as healthy'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l oracle -d 'Report AICX Oracle readiness: ready | degraded | unsafe_for_loctree_scope.'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand doctor" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand health" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand health" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand health" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand health" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand warmup" -l source-root -d 'Read provider logs under this home-shaped directory (e.g. .codex/sessions). Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME' -r -F
complete -c aicx -n "__fish_aicx_using_subcommand warmup" -s j -l json -d 'Emit JSON instead of readable text'
complete -c aicx -n "__fish_aicx_using_subcommand warmup" -s v -l verbose -d 'Verbose diagnostics: echo per-file extractor warnings to stderr'
complete -c aicx -n "__fish_aicx_using_subcommand warmup" -l project-fuzzy -d 'Opt in to project-family matching. By default project filters are exact and an ambiguous bare repository name fails closed'
complete -c aicx -n "__fish_aicx_using_subcommand warmup" -s h -l help -d 'Print help (see more with \'--help\')'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "completions" -d 'Generate shell completions for the canonical CLI grammar'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "overlay" -d 'Join catalog typed intents to the current Loctree anchor catalog'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "claude" -d 'Extract Claude sessions into local reports'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "codex" -d 'Extract Codex sessions into local reports'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "all" -d 'Extract sessions from all supported agents into local reports'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "extract" -d 'Extract sessions — one at a time, or every compatible source at once'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "conversations" -d 'Batch-export conversation JSON files without writing per-frame card files'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "catalog" -d 'Rebuild the durable extract-era session catalog (no per-frame cards)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "ingest" -d 'Ingest operator-owned source documents into the canonical corpus'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "list" -d 'List raw agent session sources on disk (pre-extraction inputs)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "sources" -d 'Audit and explicitly protect raw source roots'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "sessions" -d 'Discover and list agent sessions on disk (session surface)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "claims" -d 'Extract agent claims (audit targets) from a session'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "results" -d 'Collect repo evidence for a session\'s claims and verify them'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "clarify" -d 'Generate at most 5 A/B/C decision questions from verified gaps'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "wizard" -d 'Interactive daily-driver entrypoint for catalog, extracts, index, and doctor'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "refs" -d 'List recent extract/catalog inventory under ~/.aicx/'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "state" -d 'Manage extraction dedup state (watermarks and hashes)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "dashboard" -d 'Generate a searchable HTML dashboard from extracts/catalog, or serve it locally'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "reports" -d 'Browse workflow reports in a standalone HTML explorer'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "corpus" -d 'Audit or repair derived corpus markdown'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "reports-extractor" -d 'Deprecated compatibility shim for `aicx reports`'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "dashboard-serve" -d 'Deprecated compatibility shim for `aicx dashboard --serve`'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "utterances" -d 'List human utterances in a project window, or refuse'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "intents" -d 'Extract structured intents from the durable catalog and allowlisted session sources'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "continuity" -d 'Multi-agent continuity pack: NOW / PEERS / DECISIONS / TASKS / SOURCES / INDEX HEALTH for a project window. Live parse first, census second — never blocked on the embedder'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "tail" -d 'Print recent intents/chunks (snapshot mode); add --follow to stream new arrivals'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "serve" -d 'HTTP serves the dashboard at / and MCP at /mcp on one listener. stdio stays MCP-only'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "init" -d 'Retired compatibility shim; prints migration guidance'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "search" -d 'Search the CURRENT source/extract index. Automatically combine lexical and semantic matches when the published index contains vectors. When no index exists, the only fallback is a bounded recency-ranked filesystem search'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "eval" -d 'Run local evaluation helpers for retrieval/search quality'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "index" -d 'Build the source-driven lexical index (default) or opt-in dense CURRENT with `--semantic`. Use `--dry-run` to preview lexical parsing only'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "maintain" -d 'Run one maintenance pass: hot catalog refresh (full census only when the catalog is absent), then the incremental index'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "config" -d 'Manage `$HOME/.aicx/config.toml` for embedders and endpoints'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "read" -d 'Read one legacy archive chunk by path, file name, or `chunk:<id>` reference'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "steer" -d 'Retrieve chunks by metadata from the published CURRENT index'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "migrate" -d 'Migrate legacy ~/.ai-contexters/ artifacts into the AICX legacy archive'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "migrate-intent-schema" -d 'Classify legacy archive chunks into 11-type intent entries and report counts'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "doctor" -d 'Diagnose and optionally repair AICX home health (index, state, legacy archive)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "health" -d 'Emit the bounded AICX health report as JSON for automation'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "warmup" -d 'Warm/probe the configured local embedder before interactive search'
complete -c aicx -n "__fish_aicx_using_subcommand help; and not __fish_seen_subcommand_from completions overlay claude codex all extract conversations catalog ingest list sources sessions claims results clarify wizard refs state dashboard reports corpus reports-extractor dashboard-serve utterances intents continuity tail serve init search eval index maintain config read steer migrate migrate-intent-schema doctor health warmup help" -f -a "help" -d 'Print this message or the help of the given subcommand(s)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "codex" -d 'OpenAI Codex CLI rollouts (~/.codex/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "claude" -d 'Claude Code sessions (~/.claude/projects)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "cursor" -d 'Cursor agent transcripts (~/.cursor/projects/*/agent-transcripts)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "gemini" -d 'Gemini CLI chats (~/.gemini/tmp/<hash>/chats)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "grok" -d 'Grok CLI sessions (~/.grok)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "junie" -d 'JetBrains Junie event logs (~/.junie/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "kimi" -d 'Kimi Code CLI wire files (~/.kimi-code/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "copilot" -d 'GitHub Copilot CLI sessions (~/.copilot/session-state)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "omp" -d 'oh-my-pi / pi sessions (~/.omp/agent/sessions and ~/.pi/agent/sessions)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "agy" -d 'Antigravity CLI conversations (~/.gemini/antigravity-cli/conversations) and the IDE store (~/.gemini/antigravity/conversations)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from extract" -f -a "all" -d 'Every compatible source on this machine, in one incremental pass'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from catalog" -f -a "rebuild" -d 'Walk all source roots and rewrite `~/.aicx/catalog/sessions.jsonl`'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from catalog" -f -a "refresh" -d 'Admit new or changed sessions from a bounded hot window'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from catalog" -f -a "status" -d 'Compare durable catalog fingerprints to live agent sources (no write)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from catalog" -f -a "resolve" -d 'Resolve one session id from the durable catalog'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from sources" -f -a "protect" -d 'Opt in to local source-root protection'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from sessions" -f -a "current" -d 'Print the current agent session id for commit trailers and handoffs'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from sessions" -f -a "list" -d 'List discovered agent sessions, newest first'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from sessions" -f -a "show" -d 'Show one session\'s metadata, located by id (or a unique prefix)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from sessions" -f -a "report" -d 'Report human requests, agent claims, supporting evidence, discrepancies and clarification questions for one session'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from claims" -f -a "extract" -d 'Extract unverified claims from a session\'s conversation'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from results" -f -a "collect" -d 'Collect repo evidence (artifact existence) for a session\'s claims and fold it into verification statuses'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from corpus" -f -a "audit" -d 'Audit derived markdown corpora for Claude signature/thinking leakage and tool JSON noise'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from corpus" -f -a "repair" -d 'Repair derived markdown without inventing or summarizing semantic content'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from corpus" -f -a "validate-cards" -d 'Validate card schema v1/v2 sidecars, headers, hashes, and signal parity'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from continuity" -f -a "show" -d 'Render the continuity pack to stdout'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from continuity" -f -a "write" -d 'Write or append the continuity pack/handoff/summary to a file (append-only, deduplicated)'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from eval" -f -a "search-quality" -d 'Run/list the operator search quality seed matrix'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from index" -f -a "status" -d 'Show freshness and pending-corpus status for the semantic index'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from index" -f -a "derive" -d 'Derive project-scoped semantic buckets from the existing `_all` index without re-embedding'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from config" -f -a "init" -d 'Write a default `~/.aicx/config.toml` with cloud-embedder pre-selected. Bails if the file exists unless `--force`'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from config" -f -a "show" -d 'Display the resolved embedder configuration after merging env, `embedder.toml`, `config.toml`, and built-in defaults'
complete -c aicx -n "__fish_aicx_using_subcommand help; and __fish_seen_subcommand_from config" -f -a "inspect" -d 'Inspect the exact running binary, install shadows, config, MCP target, embedder identity, and published index generation without changing them'
