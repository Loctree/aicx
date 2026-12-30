# AICX command guide

`aicx` is source-first. Live agent logs are cataloged, rendered as readable
session extracts, and indexed into one global lexical generation. Project
selection is metadata filtering over that generation.

The authoritative grammar is always:

```bash
aicx --help
aicx <command> --help
```

## Daily path

```bash
# After the initial index, refresh recent catalog entries.
aicx catalog refresh

# Incrementally parse changed sources and publish CURRENT.
aicx index

# Search the published index. Available vectors are used automatically.
aicx search 'database migration'
aicx search -p example/orchard 'harvest report'

# Request semantic search explicitly after building a semantic index.
aicx search --deep 'harvest report'
```

`aicx index` saves readable extracts and a reuse ledger. On the next run
it can skip parsing sessions whose content, scope and privacy checks still
match. Keep the original logs to rebuild the index.

### Publication and reader lifetime

Index and scheduled maintenance publish the source versions they verified.
An active session may change during a read. AICX reports it as `deferred`
and retries it on the next run. When a previous extract is still eligible,
the index can carry that version forward. Otherwise the session is omitted
from the new generation. Stable sessions can still publish. Check
`aicx index status` for pending work.

Reuse requires a matching checksum, policy and repository scope. A truncated final
record is excluded and the complete prefix marked partial after one quiet
minute or a matching observation on the previous run. A later append
invalidates that evidence. On first use, if every source has an unfinished tail,
the command reports a wait for a stable session and exits successfully.
Complete JSON at EOF needs no newline. Malformed records remain visible in
partial coverage without forcing repeated builds on unchanged input.

A writer that changes the file during every read can delay new lines until
it pauses. In an optimized build with synthetic tool output, the following
checks measured whether a complete line was still missing after the next run.
The timing depends on machine load. An earlier verified extract stays searchable.

| Session size | Append interval | Late checks |
| --- | --- | --- |
| 3 MB | 0.2 s | None |
| 8 or 16 MB | 1 s | None |
| 30 MB | 1 s | 4 of 6 |
| 60 MB | 1 s | 4 of 4 |
| 30, 60 or 63 MB | 3 s | 1 of 12, one line present on the following run |
| 30, 60 or 63 MB | 6 or 10 s | None |
| 70, 120 or 400 MB | 1 or 2 s | None |

The parser streams files above 64 MB. A smaller file just below that threshold
can take longer to read than a larger streamed file.

A change after the read is counted for the next run. If discovery fails during
the final census, `pending_count_known` is false and `sources_deferred` is a
lower bound. The census runs before the publication lock. A competing writer,
an unsupported schema or changed privacy rules still block publication.
With no usable documents, CURRENT stays in place. A missing target or empty
pointer can be rebuilt from sources. For a zeroed pointer or truncated
manifest, run `aicx index --full-rescan`. Use `aicx index --semantic` to
restore vectors after a keyword repair.

Each search pins the generation before opening its manifest. If cleanup wins
that race, the reader follows the new CURRENT. The lexical adapter holds a
shared lock and coverage keeps a separate lease through the last receipt read.
Dashboard and MCP search handlers return result data. Neither server stores
the adapter or lease in its session state, so leaving a client connected does
not retain old generations. Cleanup requires an exclusive lock and retries
busy generations on subsequent passes.

## Human utterances

`aicx intents` classifies stored text and can exit 0 after it has dropped
records. `aicx utterances` is the listing that may be read as what a human said.

```bash
aicx utterances -p example/olive --since 2026-09-01 --until 2026-09-29
```

The first line is the real span of admitted turns and the end of the window
you asked for. Exit 0 means every session that matches the project was read
whole, at least one human utterance is in the list, and the newest admitted
turn reaches the window's end date. Catalog date does not skip a session.
A cut session, an unreadable session, an empty human list, or a span that
stops short of that date exits 2. Code-shaped lines and agent replies are
printed under `machine text`.

Checkout prefixes in `~/.aicx/.aicxignore` are part of index and cache
identity. Editing the file makes the next `aicx index` rebuild automatically;
an unreadable file or unsupported checkout glob/negation aborts rather than
indexing without the deny list.

## Background runtime ownership

Default HTTP MCP services are reader-only on macOS, Linux, and Windows.
Installers and onboarding do not opt the listener into
`--experimental-auto-refresh`. That flag remains an explicit experimental
operator choice, independent of installing or repairing a reader.

On macOS, `aicx doctor --repair-runtime` preserves the configured bind, port,
auth, allowed hosts, and log paths, repairs a missing `serve` subcommand, and
removes embedded writer ownership. Readiness requires HTTP 200 from `/health`
and a listener owned by the registered launchd job or its descendant.
Failure restores the prior MCP configuration. The separate index scheduler is
also installed transactionally; a scheduler failure reports the partial outcome
explicitly while retaining the healthy reader and attempting to restore the
previous schedule. Registration alone is not service health.

Hybrid HTTP startup binds MCP and health without scanning provider roots or
building the dashboard corpus. The dashboard initially reports
`scan_status: "not_scanned"`, `build_count: 0`, and null `generated_at`/`stats`.
An authorized browse or regenerate request loads that optional dataset.
MCP readiness is independent of dashboard data readiness.

The macOS maintenance scheduler runs `catalog refresh` and `index` in a separate
short-lived process every 2h24m. Other platforms can invoke the same explicit
maintenance commands; reader installation does not imply periodic indexing.

## Intent query cost and freshness

`intents --live` and automatically live windows of 48h or less keep fresh source
semantics. Trusted agent metadata is filtered before unrelated sources are
opened. Dates narrow individual utterance timestamps before classification and
candidate caps; a session's creation date cannot exclude its recent utterances.

When `CURRENT` is available, queries join catalog membership with the existing
source-parse ledger. Unchanged extracts are reused only after checking live
source fingerprints, ignore policy, checkout layout, source identity, and
extract checksums. Changed and unadmitted sources are read freshly; unchanged
legacy sources without reconstructable scope are reported as explicit holes.
Live queries retain source admission instead of reparsing all history.
Indexed admission scans qualifying headings before loading individual bodies,
so classification does not keep the full extract corpus in memory.

Fresh source reads reuse validated whole conversations in
`$AICX_HOME/reader-conversations-v1/`, sharing the overlay cache's validation
rules. Stable bounded projections retain their skipped-record warning on every
reuse. Transient partial reads are never trusted warm results. Old parse
ledgers without coverage receipts may accelerate unchanged reads, but explicitly
report `legacy_unknown` and incomplete coverage. No read upgrades that absence
to complete evidence or publishes `CURRENT`.

Normal maintenance keeps valid older extracts with their unknown receipts,
parses changed or new sources, and preserves settled bounded coverage. Merely
upgrading the reader does not trigger a full historical parse. An explicit
`aicx index --full-rescan` upgrades old receipts from the original sources;
run that expensive operation on the intended maintenance host.

Cold or changed sources still require parsing, and live provider-root discovery
still has a cost. `--no-live` is an explicit choice to exclude unadmitted live
sources; it is not a repair for stale or incomplete evidence.
By default, a legacy extract whose per-frame scope cannot be proven reuses an
existing reader-conversation entry only when that entry still proves the source
bytes and whole-session scope. Without that warm proof it is reported as
`legacy_scope_unproven` and keeps `complete: false` instead of triggering an
unbounded foreground history parse. Run `aicx intents --full-rescan` to parse
every selected catalog source deliberately. MCP callers use `full_rescan: true`.
This cache-only rule also covers IDs already present in `CURRENT` whose ledger
row is absent; new IDs outside `CURRENT` and rows with proven source drift still
use the checked source reader.
This bypasses CURRENT and reader-conversation reuse, but retains source
allowlists, parser size/record safety bounds, coverage receipts, agent/project
filters, and utterance-time windows; it does not promise that unsupported or
oversized provider records become lossless.
Full-history requests (`-H 0`) retain the original catalog-conversation lane,
including whole-session scope, to keep durable overlay evidence stable.

For intent queries, `--since 2026-10-01` means from October 1 onward.
`--until` supplies the inclusive upper date. Explicit ranges such as
`--since 2026-10-01..2026-10-03` retain their bounds. The separate `--date`
selector on retrieval commands retains its single-day semantics.

## Runtime artifacts

| Surface | Purpose |
|---|---|
| `~/.aicx/catalog/sessions.jsonl` | Session identity, project, agent, date, cwd, source path, title, machine, source fingerprint, and subagent provenance (`session_kind`) |
| `~/.aicx/extracts/` | Whole-session readable extract cache |
| `~/.aicx/indexed/_all/hybrid/CURRENT` | Pointer to the published global search generation |
| live agent source roots | Canonical session content |

No command in the current ingestion or indexing path writes per-frame cards.

## Wizard (terminal interface)

```bash
aicx wizard
aicx wizard --view search
aicx wizard --view search --query 'harvest report' -p example/orchard -a claude
```

Screens: `1` sessions · `2` doctor · `3` intents · `4` refresh · `5` search.
`/` from any screen opens the Search query box and switches to Search.

Wizard entry infers the exact current `owner/repo` from git origin, performs a
bounded hot refresh, and never requires a session id. Screen 4 runs hot refresh
plus incremental indexing; full rebuild remains an explicit census repair.

Search uses the same engine as `aicx search` (lexical CURRENT). Results always
declare who answered (`index CURRENT …` vs `fallback FS (bounded, recency)`).
Missing/stale index shows a drift banner + repair path — never silent empty.

JSON surfaces for plugins:

```bash
aicx search --json '<query>'
aicx sessions list --json
aicx sessions list --cwd --json
aicx sessions list -p /orchard --json
aicx sessions show --json <session-id>
# aliases also work: sessions list --format json
```

`sessions list -p` uses the same exact identity rules as search and
MCP (`owner/repo`, `/repo`, `owner/`, unique bare name). An empty list
for a resolved project prints `scanned=N; matched=0` — that is a
project miss, not a missing source tree. `--cwd` matches the current
checkout, including Grok's percent-encoded session roots.

## Catalog

```bash
aicx catalog status
aicx catalog status --json
aicx catalog refresh
aicx catalog rebuild
aicx catalog resolve <session-id>
```

`catalog status` compares durable `sessions.jsonl` fingerprints to live agent
source roots **without writing**. Classes:

| Class | Meaning | Operator move |
|---|---|---|
| `current` | catalog size+mtime matches live file | none |
| `stale` | same session, live append/edit | `aicx catalog refresh`; index already re-parses on live fp |
| `unadmitted` | live primary source not in catalog | `aicx catalog refresh` |
| `missing_source` | catalog path does not resolve here | fix paths / sync sources onto this host |
| `fingerprint_unknown` | no usable stats | rebuild to stamp `source_len` / `source_mtime_ns` |

Readiness values: `missing` · `empty` · `fresh` · `needs_rebuild` · `sources_missing`.

Orthogonal surfaces:

- **catalog status** = will rebuild admit/change identity rows?
- **index status** = is CURRENT lagging the catalog/corpus?

`catalog rebuild` walks the registered Claude, Codex, Cursor, Grok, Gemini,
Junie, Kimi, Copilot CLI, oh-my-pi / pi, Antigravity CLI, and
Vibecrafted runtime roots. It writes the compact catalog and prints counts,
including `pending_chunks`. It does not materialize session content unless
`--with-chunks` is passed, which drains the lag through `aicx index`.

`catalog refresh` scans only a bounded hot window, merges new/changed sessions
under the catalog lock, and reattributes existing rows whose `cwd` resolves to
a git origin. It refuses to create an initial partial census: one full rebuild
is still required on a new AICX home.

`$AICX_HOME/.aicxignore` is the operator deny list for search memory. Each
line is a checkout path (`~/Repozytoria/moje_prywatne` or absolute). That
directory and every repo under it are excluded at **frame** grain: a
session that wandered in for one turn still indexes its other project
buckets. Re-run `aicx index` after editing the file (cached extracts are
not reused while ignore rules are present).

A rule is matched in every spelling both sides can produce. Scope resolution
stamps frames with the canonical repo root, so a rule written the way you see
the path (`/var/…`, or a checkout reached through a symlink) still hides the
frame recorded as `/private/var/…`. Write the path you use; matching resolves
the rest. Spellings are reconciled through this host's filesystem when the
index runs: the recorded spelling always matches literally, while a spelling
reached through a symlink matches only while that link still resolves here.
Only a spelling absolute on this host is resolved: a Windows rule read on
Unix, or a relative cwd, is compared as written, never against the directory
`aicx` runs in. A Windows drive rule (`D:\work\private`) matches in any letter case, as
Windows resolves the path, also where the checkout is gone or the rollout is
read on another OS; a Unix path keeps its case.

A frame is judged on every path its turn window ran in, not only on the scope
it is served under: each tool-call `workdir` the window recorded, and the
recorded cwd whenever the scope verdict replaced it (a re-scope serves the
workdirs' repo root, a conflict serves no cwd). A session run from a denied
checkout stays hidden when its window is attributed to another repository,
and a conflict that touched a denied checkout is hidden as a whole. Windows
merged into one span are judged on the union of their paths, which can hide
a neighbouring frame too — the filter fails closed on purpose.

The deny list's identity covers where its rules RESOLVE, not only how they are
written: retarget a symlink a rule points through and caches built under the
old target are invalidated, so the newly denied checkout cannot be republished
from content filtered under the previous one.

### Multi-machine / sync (operator truth)

1. **Session JSONL sync** — catalog only discovers files under this host's agent
   roots (`~/.claude/projects`, `~/.codex/sessions`, `~/.cursor/projects`, `~/.gemini/tmp`,
   `~/.grok/sessions`, `~/.junie/sessions`, `~/.kimi-code/sessions`,
   `~/.copilot/session-state`, `~/.omp/agent/sessions`, `~/.pi/agent/sessions`,
   `~/.vibecrafted/control_plane/runtime_runs`).
   Drop synced JSONL into those trees, then `catalog status` → `catalog rebuild`.
2. **No alternate daily store intake** — there is no second "drop folder" for
   sessions. `AICX_HOME` / `[storage].home` relocates the **whole** home
   (catalog + index + extracts), not a parallel session root.
3. **Copying only `sessions.jsonl` fails** — rows keep absolute `source_path`;
   the indexing host must open those paths. Symptom: `missing_source`.
4. **0.6b next to 8b** — dense generations are model+dimension locked
   (fail-closed). Do not merge laptop 0.6b dense into the owner's 8b CURRENT.
   Rebuild lexical CURRENT on the owner host from shared sources; optional
   dense on that same embedder only.
5. **One host as index owner** — recommended: the owner host runs `catalog rebuild` +
   `index`, hosts embedder (`config.toml` cloud URL), and
   `aicx serve --transport http --auth-token … --allowed-host <tailscale-name>`.
   Remotes use streamable HTTP MCP with Bearer (not OAuth). See
   [MULTI_MACHINE.md](./MULTI_MACHINE.md).

## Extract

```bash
aicx extract claude --session <session-id> --conversation
aicx extract codex --session <session-id> --conversation
aicx extract cursor --session <session-id> --conversation
aicx extract grok --session <session-id> --conversation
aicx extract gemini --session <session-id> --conversation
aicx extract copilot --session <session-id> --conversation
aicx extract omp --session <session-id> --conversation
```

Use `--output <path>` for an explicit file. Session mode resolves through the
catalog and opens only an allowlisted, canonical source path.

Copilot CLI also supports bulk extraction, conversation JSON exports, briefs,
intents, index/search, and the same MCP tools as other providers. The provider
name is `copilot`; `copilot-cli`, `github-copilot`, and `github-copilot-cli`
are accepted aliases.
See [COPILOT_SESSIONS.md](COPILOT_SESSIONS.md) for source layout and coverage.

```bash
aicx extract all --provider copilot --conversation
aicx conversations --agent copilot --hours 0 --out-dir ./conversations
aicx extract copilot --session <session-id> --brief
aicx extract copilot --session <session-id> --agent-commands --result full
aicx intents --agent copilot --hours 0 --emit json
aicx search 'past decision' --agent copilot --hours 0 --json
```

oh-my-pi and upstream pi use the same surfaces. The provider name is `omp`;
`pi` and `oh-my-pi` are accepted aliases. Both `~/.omp/agent/sessions` and
`~/.pi/agent/sessions` are one agent. Nested tool-log directories are not
sessions. See [OMP_SESSIONS.md](OMP_SESSIONS.md).

```bash
aicx extract omp --session <session-id> --conversation
aicx extract pi --session <session-id> --conversation --user-only
aicx extract all --provider omp --conversation
aicx conversations --agent omp --hours 0 --out-dir ./conversations
aicx intents --agent omp --hours 0 --emit json
aicx search 'past decision' --agent pi --hours 0 --json
```

Antigravity CLI uses the same surfaces. The provider name is `agy`;
`antigravity` and `antigravity-cli` are accepted aliases. Both
`~/.gemini/antigravity-cli/conversations` and
`~/.gemini/antigravity/conversations` are one agent. A session is a
`<cascade-uuid>.db`. Legacy `.pb` exports stay on Gemini
(`gemini-antigravity`). See [AGY_SESSIONS.md](AGY_SESSIONS.md).

```bash
aicx sessions list --agent agy
aicx extract agy --session <cascade-id> --conversation
aicx extract antigravity-cli --session <cascade-id> --conversation --user-only
aicx extract all --provider agy --conversation
aicx conversations --agent agy --hours 0 --out-dir ./conversations
aicx intents --agent agy --hours 0 --emit json
aicx search 'past decision' --agent antigravity --hours 0 --json
```

### Projection flags

Every extract flag below populates one `ProjectionSpec`
(`src/extraction/projection.rs`, contract:
[OUTPUT_PROJECTION_CONTRACT.md](./OUTPUT_PROJECTION_CONTRACT.md)). Flags never
mutate the substrate: the same session under `--user-only` and under
`--result full` is one parse, two views.

```bash
aicx extract codex --session <id> --conversation                  # user and assistant messages with `$ cmd [N lines, sha256:…]`
aicx extract codex --session <id> --conversation --dialog        # + delayed human speech (echo-bus / queue) with seals
aicx extract codex --session <id> --conversation --result head=5 # first 5 lines of each retained shell result
aicx extract codex --session <id> --conversation --result full   # whole retained result bodies
aicx extract codex --session <id> --lineage                      # walk session_meta.forked_from_id parents (unbounded)
aicx extract codex --session <id> --lineage=1                    # at most one parent
aicx extract claude --session <id> --brief                       # distilled handoff brief: outcome → decisions → gates → open questions, per segment
aicx search "irrigation" --kind decision -p example/orchard      # sessions with a decision candidate
aicx extract codex --session <id> --kind human,echo_seal         # frame kinds only
aicx extract codex --session <id> --kind inter_agent             # inter-agent lane (never rendered as assistant)
aicx extract codex --session <id> -H 6 --conversation            # window on the view (0 = unbounded, the default)
```

| Flag | View |
|---|---|
| (none) | `human` + `assistant_final` + `shell_action` stubs. Cardinality, seals, `$ cmd [N lines, sha256:…]`. |
| `--dialog` | Delayed human speech (`echo_seal`: echo-bus / `queue-operation`) as speech, with its seal timestamp. |
| `--result none\|head=N\|full` | Retained shell result body. `none` is the stub (default); the hash names the same body `full` prints. |
| `--lineage[=N]` | Lineage **graph**: parents from the provider's declared pointers (Codex `forked_from_id`, `parent_thread_id`) resolved through the session catalog — meta, never filenames. Emits `lineage[d]: <agent> <thread> <- <parent> via declared_fork\|parent_thread\|shared_prefix` lines plus one line per compaction epoch; parents are parsed once each through the same view and laid under the child **without doubling inherited history** (shared records once, tagged `inherited_from`; the parent's own continuation tagged `parent_only`). Needs `--session`. |
| `--kind <token>` | Frame kind filter: `human`, `echo_seal`, `shell_action`, `inject`, `assistant_final`, `lineage_meta`, `inter_agent`. Unknown tokens refuse (`invalid_kind_token`). |
| `--user-only` | Role axis `Human` only (also drops shell actions). Same spec on the MCP `aicx_session` surface. |
| `-H/--hours N` | Window on the view. `0` = unbounded; no silent 30-day default. |
| `-p/--project` | Identity on the view, not on the parse. |
| `--max-message-chars N` | Dialogue truncation; `0` = unlimited. Never touches result bodies (`--result` does). |

`inject` (harness reminders, compaction replays, agent instructions) never
enters intent distillation, and neither does the `inter_agent` lane —
`aicx intents` reads `human` + `echo_seal` only.

The model carries the parser’s `FrameClass` on every turn it
owns, so `--dialog` reveals `echo_seal` by class and `--kind inter_agent`
selects the inter-agent lane by class (it rides the system lane, never
`assistant`). Claude sources carry no session-level parent pointer; a
`/fork` shares its origin's record prefix and `--lineage` says so instead
of guessing. `aicx_session` (MCP) returns the tagged `conversation` ref, the
session's `scope_status` and its compaction epoch count next to the
messages. `aicx continuity` refuses to distill one history from a window
whose only work is mixed-workstream sessions (`mixed_workstream` refusal)
unless asked to — also when the project filters had already removed every
frame of those sessions, so such a window never passes as an empty pack. A
window whose only such work ran in one checkout other than its cataloged one
refuses too, as a plain error, since `mixed_workstream` describes more than
one scope.

Project-filtered queries (`-p`) are fail-closed inside mixed sessions. A turn
window whose executable tool calls consistently name one foreign `workdir`
takes that repo as its effective scope (the `turn_context` baseline is only
the default); two proven repo identities make the window a conflict, while
unresolvable (historical or foreign-machine) workdirs that are not the
baseline leave a durable unattributed mark — never a positive attribution,
never proof of divergence, and frames carrying it never inherit any project
bucket. Evidence that exists but could not be read is unattributed for the
same reason, whether it was too large for the bounded reader's per-record cap
or malformed: why we could not read it makes no difference to the scope. That
decision is made structurally, so an oversized payload cannot spend its own
unreadable bytes arguing it was never a tool call, and a record type counts as
read only when its value was: a payload `type` cut off mid-value proves
nothing. Tool-call arguments that parse as a JSON object are read
structurally: only their top-level `workdir` names the call's directory — a
string is a path, `null` or a number is none, any other value is unreadable —
so a nested `options.workdir`, or a `workdir` a command string spells out,
names nothing. Arguments that parse as any other JSON value (an array, a
string) are data, not code, and name no directory. The rules below read code,
and arguments that do not parse.
A `workdir` that a tool call writes but does not state is unreadable
too — a JavaScript template literal that interpolates, a literal that never
closes, or a value that is not a literal at all (a variable, an expression,
one that opens with punctuation such as `[root, repo].join('/')`, the
shorthand `{cmd, workdir}`). `null`, `undefined` and a number are no evidence
only as the whole value (`undefined ?? otherDir` is an expression), and only
the whole property name `workdir` is read, only as an object property (right
after `{` or `,`): prose and a path a string merely quotes name nothing. A
`workdir` property written inside a string, a template or a comment —
`'{workdir: "/x"}'`, a shell command that echoes one, a commented-out call — is
unreadable, never a path: the call beside it may name no directory at all. A
computed key is the same property, so `{cmd, ["workdir"]: targetDir}` is read
like `workdir: targetDir`; `[workdir]` is not, since it names whatever the
variable holds. A key is read as JavaScript evaluates it, so `workdir`
and `"workd\x69r"` are the `workdir` key. An `exec_command` whose argument is
not all written at the call is unreadable as well: a variable
(`tools.exec_command(args)`), an object with a top-level spread
(`{cmd, ...opts}`), a key computed from code (`{cmd, [key]: dir}`), an
accessor or a method (`{get workdir() {…}}`), or one that never closes. A
spread nested deeper feeds another property, and a string argument or none
names no directory. A readable `workdir` names the directory only as a
top-level property of the call's own argument: in code, of the object literal
passed straight to `exec_command(`; in arguments that do not parse, of the
argument object or of its body alone. Anywhere else it is unreadable, never a
path — `const metadata = {workdir: "/repo/foreign"}`, an options object
spread or passed by name, a nested `options.workdir` or
`env: [{workdir: …}]`, an aliased call, another tool's argument — so the
window is unattributed instead of re-scoped to a directory no call ran in.
Comments are skipped wherever JavaScript allows them, before the key as well
as before the value, so `{cmd, /* note */ workdir: targetDir}` is read. A readable value runs to the quote that opened it, in any of the three
quote styles, so `"/Users/user/O'Brien/repo"` is one path, and it counts only as
the whole value: `"/repos/olive" + "-private"` is an expression and
unreadable. Backslashes stay as written, so `C:\repo\crate` is read, except
that an escape able to spell a dot, a separator or a drive colon (`\x2e`,
`\u002f`, `\56`, `\.`, `\/`, `\:`, or a backslash before a line break) makes
the literal unreadable: `"/repo/\x2e\x2e/foreign"` runs in `/foreign`. Both Codex readers —
the full adapter and the bounded reader for over-cap rollouts — scope the
same call types, and both treat a `turn_context` without a cwd as a turn
whose directory is unknown: it is unattributed unless its tool calls place it,
so its frames never inherit the session bucket. A source that records no
per-turn cwd at all is not withholding one. Scope is judged on every frame a
reader produced, tool calls included, before the signal projection: a turn
window whose only record is a readable call still counts in both readers,
since the call is a turn of its own. In the bounded reader that
holds for a call it could not read as well; the full adapter does not yet
keep a window whose only record is an unreadable call, so that window's
verdict is lost there.
Frames withheld that way are reported, not silently gone. An unplaced window
keeps the cataloged cwd, so its session is neither foreign nor mixed and is
served from its placed frames; the frames the filter withholds are named in
`unplaced_scope` (agent, session, frame count), counted in the completeness
`unplaced_frames` field with a warning, and an answer missing any is not
`complete`. `aicx continuity` lists those sessions in NOW and refuses a window
with nothing else to distill, instead of rendering it as an empty pack.
Within a mixed
session a frame must positively prove membership in the requested project —
silence and conflicting evidence never inherit the session bucket — while
homogeneous sessions keep the legacy bucket inheritance.

Membership is decided by **repository identity, never by path prefix**: a
nested checkout or submodule sits lexically under its parent checkout and is
a different repo, so its frames do not join the parent's bucket — and the
legacy path-segment fallback does not re-admit them either, however the path
happens to be spelled. Lexical containment survives only where identity is
unknowable — a workdir that does not exist on this machine — and there a
Windows spelling is compared the way Windows resolves it (either separator,
letter case ignored), a Unix spelling byte for byte; a UNC root is the whole
`\\server\share` (or `//server/share`, while three or more leading `/` stay a
Unix root), so `..` never climbs out of the share; a path rooted without a
drive (`\repo`, or `/repo` when the turn's cwd has a drive) sits on the drive
of the turn's cwd, and a
drive-relative one (`D:orchard`) joins the turn's cwd only on that same drive —
on any other drive it is unreadable evidence. Identity is
canonical (one checkout reached two ways is one repo) and existence-checked (a
deleted subdirectory does not inherit its ancestor's `.git`); a relative
`workdir` resolves against the turn's cwd, never against the directory `aicx`
runs in. A window that ran tools in both the baseline and another checkout is
a conflict, not a re-scope. Branch drift is not scope drift: a session that
switches branch inside one unchanged checkout stays a normal, fully attributed
session. Neither is a move within one checkout: a session is mixed only when
its cwds name more than one repository, so `cd` from `/repo` into `/repo/pkg`
keeps it homogeneous while a nested checkout still counts on its own. A cwd
that no longer exists counts as part of an observed checkout that plausibly
contains it, unless `.gitmodules` there declares it a submodule. Scope is
judged on the whole session before the frame-kind filter
narrows it to one role — and before `.aicxignore` hides a checkout. A hidden
repository is counted as a scope and never named, so a session whose own
baseline is hidden cannot pass as homogeneous and hand its remaining frames to
the cataloged project.

**Membership fails closed; identity fails open.** These are different
questions, and a path that no longer exists gets a different answer from each.
May this frame be served as project P? Only if membership can be proven, so a
live checkout never claims a path it cannot prove. Is this a *second*
repository? Only if that can be proven too — an unattributed window has its
frames dropped outright, so counting every deleted `target/`, cleaned-up
worktree or removed temp directory as a foreign repo would silently delete
ordinary operator evidence. The one missing path that keeps its own identity
is a submodule the parent still declares in `.gitmodules`. A bare nested
checkout that was deleted leaves no such trace, is indistinguishable from any
other deleted directory, and is absorbed by its parent: a deliberate trade,
made in favour of keeping evidence over chasing a leak that only exists for
repositories that are already gone.

A session whose frames are *consistently* re-scoped to one foreign checkout is
internally homogeneous and still foreign: whole-session attribution applies
only when the observed scope is also the cataloged one. The same verdict puts
the session in the `mixed_scope` list, so work the filter removes wholesale is
reported rather than silently gone; the list carries the session's own cwds,
never the cataloged path. Every session on that list is counted in the
completeness `mixed_scope_sessions` field with a warning, and an answer
missing any is not `complete`. The Markdown answer of `aicx intents` and MCP
`aicx_intents` carries no completeness, so it ends with a note counting the
sessions not served whole and the unplaced frames; an answer the filters
emptied no longer reads as a project with nothing in it. A frame whose cwd resolves to a
real checkout here and cannot prove membership is dropped rather than handed
to the legacy path-name filter: a checkout at `…/olive/vendor/orchard-bus` spells
`olive` without being it, and that fallback exists only for paths that resolve
to nothing at all — the frame's cwd and the session's checkout alike. A frame
cwd gone from this host is dropped beside a live session checkout, or when the
session records no checkout, because a removed `vendor/orchard-bus` spells
`olive` just as well.

A submodule is recognised from the checkout root's `.gitmodules`, whatever
subdirectory the session ran in, and its descendants belong to it: a vanished
`vendor/orchard-bus/src` is inside the declared `vendor/orchard-bus`. The boundary
is a path component, so `vendor/orchard-bus-old` is an ordinary directory. Under
a Windows root a declaration is matched the way containment compares paths,
ignoring letter case and separator, so a vanished `C:\Repo\vendor\orchard` is
the declared `Vendor/Orchard`.

A cataloged row with a project but no cwd gives membership nothing to prove
itself against, which is not the same as proving it: when its frames name a
cwd, the session is routed through the census lane rather than published whole
under the row's project, and each such frame must prove membership on its own.
A frame that records no cwd has no scope evidence either way: it keeps the
row's project, as before, unless the session is mixed.

Where a frame's scope came from is recorded in two places for two reasons. The
cwd the rollout wrote down is a fact and is never overwritten; this host's
resolution of it into a repository root is kept separately, because resolution
depends on which checkouts exist here and must not change the session's
canonical fingerprint. `aicx index` reports `unchanged`, and reuses cached
extracts, only while that repository layout still holds for every working
directory a session recorded — turn cwds and tool-call workdirs alike, including
one its parent checkout absorbed: create or remove a nested checkout, or edit
`.gitmodules`, and the affected sessions are reparsed even though their source
bytes and catalog rows are unchanged.

**What this removes, and what it does not re-home.** Foreign frames are
removed from the parent project's answer; they are *not* re-filed under the
foreign project. Both intent lanes iterate sessions by their cataloged
project, so a session cataloged as `olive` never appears under
`-p orchard-bus`, whatever its frames' effective scope. Per-frame re-homing is a
separate change.

The committed index stores whole-session chunks, so it cannot express that
per-frame verdict: chunks flagged mixed or unattributed at index build — and
chunks from a generation built before those flags existed, which state nothing
about their scope — are re-sourced through the census lane — a re-source that fails (source moved or
deleted) is counted in `source_errors` and makes the answer incomplete, never
silently dropped. A re-sourced session is re-checked against the requested
project first, because the catalog can have been reattributed since the index
was built.

Codex approval/guardian subagent sessions
(`session_meta.source.subagent`, cataloged as `session_kind`) are control-plane
machinery: their wrapper prompts and verdicts are preserved whole in the
catalog, extracts and forensic search as audit evidence, but
`session_kind = subagent:guardian` sessions never enter the operator
project-intent stream. The match is **exact**: any other subagent nickname
(`subagent:Hooke`, and even `subagent:guardian-helper`) is an ordinary
subagent doing real work and keeps its intents. The cataloged `session_kind`
column is a cache, not the authority — the census hot refresh never revisits
an unchanged source, so rows cataloged before the column existed keep `null`.
Both intent lanes therefore resolve provenance from the rollout header when
the column is empty; no catalog rebuild is a prerequisite for the guardian
contract, and `aicx catalog rebuild` is what refreshes the stored column. The
header probe reads as far as the catalog reads a header (128 records, 256 KiB
in total), and past a `session_meta` record that names no provenance. The
256 KiB caps the reader itself, as it caps the catalog's header read: an
over-cap record inside the header is drained and the probe reads on, while one
larger than the whole header ends the probe as it ends the header. Provenance
past the header is recorded by the full discovery scan of
`aicx catalog rebuild`, and every lane reads that column before it probes.
`aicx index` reuses a cached extract only while the
catalog's `session_kind`, when set, is the one stored at parse, so a rebuild
that names a session guardian takes effect over unchanged source bytes. A guardian stays out of the `mixed_scope` list as well, even when
the frame-kind or privacy filter leaves none of its frames, so it cannot make
`aicx continuity` refuse.

Batch report export remains available through `aicx claude`, `aicx codex`,
`aicx all`, and `aicx conversations`. Those commands write requested reports,
not card-mill files.

## Index

```bash
aicx index --dry-run
aicx index                    # refresh the index, preserving its embedding configuration
aicx index --semantic                         # build semantic passages or resume embedding
aicx index --semantic --dry-run               # review passage counts, destination, and disk space
aicx index --semantic --ready-only            # publish vectors already on disk and pause embedding
aicx index --semantic --re-embed              # approve embedding with a different embedder
aicx index --full-rescan
aicx index status             # lexical_status + dense_status planes
```

Persistent indexing always owns the global `_all` generation. `-p` on
`aicx index` limits dry-run inspection only; `aicx search -p` filters the
global catalog metadata.

### Published index contents

| Command | What it publishes |
|---|---|
| `aicx index` | Tantivy on first use. After passage indexing is enabled, refreshes lexical and semantic data together with the same embedder |
| `aicx index --semantic` | Lexical + `dense.exact_mmap_v1.bin` via configured embedder |
| `aicx index --semantic --ready-only` | Lexical + ready vectors from `CURRENT` and checkpoints. Lists missing passages by session ID and count. |

Default search uses the published semantic vectors automatically when available.

Incremental reuse is gated by the live source fingerprint. A changed existing
session reparses on the next run even when no catalog rebuild happened.
`--semantic` will rebuild when dense is missing even if lexical CURRENT
already matches.

Once passage indexing is enabled, ordinary and scheduled index runs reuse
vectors by content and embedder identity. They embed only missing passages.
If the model, endpoint, dimension, distance, or input contract changes, run
`aicx index --semantic --re-embed` to approve the change. On a failed refresh,
`CURRENT` stays on the previous generation.

The semantic dry run reads the existing catalog without refreshing it. It reports
ready and missing passages, missing text bytes, the model and destination, and
required and available disk space. The preview needs no provider connection or
API key and leaves the index and checkpoints untouched.

Ready-only indexing needs no provider connection or API key. It refuses to publish
if no ready vector exists. The published index keeps new embedding paused across
ordinary, scheduled, and MCP refreshes, while continuing to update keyword search
and reusing ready vectors. Run `aicx doctor` to check the pause or
`aicx index --semantic` to resume it. Semantic search still sends the text of the
query to the configured embedder. Preview and ready-only stop if the local model's
identity cannot be determined without loading its weights.

The pause also covers `aicx warmup` and `aicx overlay`. See
[Intent overlay](#intent-overlay). `aicx doctor` can still send a fixed probe text
to the embedder, never session text.

Upgrade all writers before relying on the pause. AICX 0.17.7 does not recognize it
and can send the missing passages during a later refresh. New generations bind privacy policy and payload integrity,
and searches expose `index_snapshot.freshness` as `current`, `stale` or `unknown`.
See [Durable semantic memory](semantic-memory.md) for migration and retention.
MCP callers can use `aicx_search` with `{"query":"question"}` for automatic retrieval.

Signal filtering keeps user messages, agent replies, plans, and reports while
dropping tool-call noise, internal thought, system reminders, and image/base64
payloads.

## Search

```bash
aicx search <query>
aicx search -p owner/repo <query>
aicx search -p owner/ <query>
aicx search -p /repo <query>
aicx search --deep <query>
aicx search --no-semantic <query>
aicx search --session <session-id> <query>
aicx search --session <session-id> --literal --context 4 <query>
aicx search --json <query>
```

Search uses the published Tantivy index and adds dense retrieval when CURRENT
advertises vectors. CLI and MCP first capture validated Tantivy results with
the same filters and retain them if dense retrieval fails. JSON identifies the failed layer in `dense_fallback` and
reports the actual backend in `oracle_status`. Base read and privacy errors
fail the request. A missing index permits the existing filesystem fallback.
CLI `--no-semantic` requires a published lexical generation.

Ordinary CLI and MCP search keep the results from the last successful stage.
Tantivy serves lexical search. When the dense leg succeeds, the hybrid results
can be reranked. The decision model runs after successful reranking. If it
fails, the reranked hits remain available.

With no `[retrieval.reranker]` section, AICX checks the local model catalog on
`127.0.0.1:12346`. It uses the model when the catalog advertises a single
reranker. For another reranker, or to add a decision model, set the full endpoint
URL and model in `[retrieval.reranker]` or `[retrieval.decision]`. The endpoint
is active by default. Set `enabled = false` to turn the stage off. The commented
examples in `aicx config init` show the limits and optional `api_key_env` name.
`aicx config show` and
`aicx config inspect` display each stage's status. Decision protocols are
`responses` (default), `chat_completions`, and `systemone`.
Set `max_refinements = 0` to stop after the assessment.

Intern-Decision uses `protocol = "systemone"` and the exact `/v1/systemone`
URL and served model ID. AICX sends the query and up to four snippets (4096
UTF-8 bytes each) as text. It requests one binary assessment for sufficiency
and one for each snippet in the same call. It reports the calibrated
`sufficiency_probability` and returns a sufficient assessment at 0.8 or
above when at least one snippet scores above 0.5 for support. These initial
cutoffs await calibration on AICX queries. The scorer never requests a
second search.

Reranking defaults to 12 candidates, with a configurable cap of 50. The
automatically discovered local reranker uses the full 50-candidate cap. Requests
send both `top_n` and `top_k` for servers using either limit name. The response
must cover every submitted candidate; incomplete or invalid rankings preserve
the earlier results and report a failed stage.

Explicit `--rerank` or `--decide` requests a configured stage independently.
For MCP, use `rerank: true` or `decide: true` to request a stage, and `false`
to skip it for one request.

JSON responses report optional-stage diagnostics in `retrieval_quality`. A missing configuration,
unavailable endpoint, or malformed reply is reported alongside usable hits.
The text view prints a stage summary to stderr. These flags apply to published
search results, including `--evidence`. Passage lookup with `--session` rejects
explicit quality flags. Model input uses complete focused passages. A document that exceeds the
configured model budget produces a stage diagnostic instead of silent
truncation. Exact project names in the query take precedence over the
cross-encoder order, and the model ranks results within that project scope.

Filesystem fallback reports requested stages as skipped.

`--session` is the last-mile passage route after a session-level hit. It reads
the cached whole-session extract when present; otherwise it parses the live
source through the same signal-only path as the index without writing a cache.
Token matching is the default. `--literal` performs an exact,
identifier-boundary match. Passages are source ordered, stably numbered, and
include a line span, source path, and ±2 context lines by default (`--context
N` overrides it).

Search hits render through the same `ProjectionSpec` as extract: `-p`,
`-H`, `--since`/`--until`, `--score`, and `--frame-kind` populate the spec;
`--dialog`, `--result none|head=N|full` apply to hit rendering (a `tool_call`
hit collapses to `$ cmd [N lines, sha256:…]` by default). `--lineage[=N]` is
accepted for grammar parity and reported as not applied — hits are chunks,
the parent walk lives on `extract`. `--kind` on search stays a document class
(`conversations`, `plans`, `reports`, `other`) or a decision filter
(`decision`). Frame kinds go through
`--frame-kind` (`user_msg`→`human`, `agent_reply`→`assistant_final`,
`internal_thought`→`inject`, `tool_call`→`shell_action`).

Every search prints `scanned N of M sessions; skipped: ...` to stderr.
Machine-readable output also carries the same structured `coverage` object.
Missing CURRENT rows are counted per extractor (for example,
`gemini_unindexed=116`) instead of becoming silent holes.

Project filters are exact by default. Ambiguous bare repository names fail
closed; `--project-fuzzy` is an explicit opt-in.

## Intent overlay

```bash
aicx overlay --repo /path/to/repository --format json
# Explicitly bypass derived feed/conversation and output caches:
aicx overlay --repo /path/to/repository --format json --rebuild
```

The published `loctree.overlay.intent.v1` JSON and full-history evidence are
unchanged. Warm calls validate live source fingerprints before using cached
catalog intents. Changed sessions are parsed once for both message lanes;
concurrent producers serialize through an advisory lock. Stderr reports
`source_sessions_parsed`, `source_sessions_reused`, and `feed_cache_hit` without
polluting stdout JSON. This command does not rebuild or publish the search
index. See [OVERLAY.md](./OVERLAY.md) for the complete cache contract.

To group similar claims, the command sends the text of new claims to the
configured embedder. A cloud embedder receives it only when the published index
has semantic vectors from that embedder and embedding is not paused. Without a
semantic index, after `aicx index --semantic --ready-only`, after a change of the
model or address, or when the index cannot be read, the command sends nothing. It
then uses stored vectors and groups new claims only when their text is identical.
Loctree can start this command in the background when its copy of the overlay is
out of date.

## Status and diagnostics

```bash
aicx index status
aicx health
aicx doctor
aicx wizard
```

`index status` is bounded and reports `missing` or `pending_scan_timeout`
instead of silently walking the operator home without a deadline.

The wizard's Refresh screen runs `catalog refresh` followed by incremental
`index`; it does not turn the daily UI into a full source-root walk.

## Legacy archive and migration

`store` is an alias for `catalog`. For example, `aicx store status` checks
the session catalog. The alias does not write legacy cards.

Read-only legacy archive and doctor/quarantine surfaces remain so operators can
inspect or recover files under `~/.aicx/store/`. `aicx migrate` and
`aicx migrate --cards-v2` are recovery tools for those existing artifacts;
they are not part of the live catalog/extract/index path.

Destructive removal of retired NDJSON index artifacts remains an explicit
operator action. The application does not delete `~/.aicx/indexed/*`
automatically.

## Project filter grammar

Accepted repeatable forms:

```text
-p owner/repo   exact project
-p owner/       every repository under an owner
-p /repo        repository name across owners
-p name         unique exact owner or repository; ambiguity fails
```

Comma lists and repeated flags form a union. Substring matching is not the
default contract.

## Machine-readable output

Commands that support `--json` emit structured stdout. Diagnostics and
progress go to stderr. Consult the command-specific help for exit codes and
the exact JSON envelope.

### Continuity clocks, coverage, and provenance

`aicx continuity show -p /orchard -H 96` selects utterances in an inclusive
UTC window `[now - 96h, now]`. The session may have started before that window.
Unknown utterance time is withheld and counted; touching a source file does not
supply conversation time. Reproduce a historical window with
`--until 2025-01-01T12:00:00Z --no-refresh`. `continuity write` accepts the same
`--until`; MCP `aicx_continuity` accepts the optional RFC3339 `until` parameter.
`-H 0` selects recorded history through the window end and retains undated
claims as explicitly unknown-time candidates.

The head of the pack distinguishes considered, catalog-admitted, live,
qualified, and represented sources, with provider counts before and after
rendering. SOURCES lists sources of retained records; its 20-row limit is a
render limit, and omissions are disclosed. Candidate/task budgets, unreadable
or partially parsed sources, unknown timestamps, mixed/unplaced scope, and
section limits remain visible in `--for-inject`. Index readiness describes
index health and does not certify project-memory coverage.

Raw claims retain provider, full stored session id, source path, frame/line
locator, role, UTC timestamp, scope and verification status. A human role and a
classifier label still mean a candidate, not an authenticated user decision.
Quoted/fenced agent material is not promoted to fresh human directives. Human
request/constraint candidates precede peer claims; an unrelated Outcome never
closes every request in the session. Without explicit resolution evidence,
requests remain unresolved candidates. Existing matching checklist events
continue to resolve only the corresponding task.

Codex root scope can be recovered from bounded, identity-checked source
metadata when an old catalog row lacks cwd/project. This read-only recovery
does not rewrite the catalog or transfer a mixed thread to another project.
Foreign, hidden and unplaced work remains withheld. Provider support follows
the running build; unsupported sources are coverage errors.

For a metadata-only developer trace (no conversation payloads):

```bash
cargo run --example continuity_trace -- "$HOME/.aicx" /orchard \
  2025-01-01T12:00:00Z FULL_SESSION_ID
```
