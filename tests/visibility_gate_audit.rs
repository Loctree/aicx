#![cfg(feature = "app")]

//! Architectural overview and behavioral guard for the shared `.aicxignore`
//! visibility gate (`aicx::visibility::VisibilityPolicy`).
//!
//! 1. Fails if a new top-level CLI subcommand, nested `#[derive(Subcommand)]`
//!    variant anywhere under `src/`, or MCP tool in `src/mcp.rs` is added
//!    without being explicitly audited and classified here.
//! 2. Fails if any production source file under `src/` converts a policy load
//!    error into "no rules" via `.ok()`, `.unwrap_or*`, or `let Ok(...)`.
//! 3. Verifies every read and export surface routes through `VisibilityPolicy`.
//! 4. Exercises the compiled `aicx` binary on hidden and mixed sessions in an
//!    isolated synthetic home.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{Duration, Utc};

struct SandboxDir(PathBuf);

impl SandboxDir {
    fn new(prefix: &str) -> Self {
        let unique = format!(
            "{prefix}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).expect("create sandbox dir");
        Self(dir.canonicalize().expect("canonical sandbox dir"))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SandboxDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const READ_OR_EXPORT_CLI_COMMANDS: &[&str] = &[
    "All",
    "Claims",
    "Clarify",
    "Claude",
    "Codex",
    "Continuity",
    "Conversations",
    "Corpus",
    "Dashboard",
    "DashboardServeLegacy",
    "Eval",
    "Extract",
    "Intents",
    "Overlay",
    "Read",
    "Refs",
    "Reports",
    "ReportsExtractorLegacy",
    "Results",
    "Search",
    "Serve",
    "Sessions",
    "Steer",
    "Tail",
    "Utterances",
    "Wizard",
];

const CONTROL_PLANE_CLI_COMMANDS: &[&str] = &[
    "Catalog",
    "Completions",
    "Config",
    "Doctor",
    "Health",
    "Index",
    "Ingest",
    "Init",
    "List",
    "Maintain",
    "Migrate",
    "MigrateIntentSchema",
    "Sources",
    "State",
    "Warmup",
];

const READ_OR_EXPORT_NESTED_SUBCOMMANDS: &[&str] = &[
    "ClaimsCommand::Extract",
    "ContinuityAction::Show",
    "ContinuityAction::Write",
    "CorpusCommand::Audit",
    "CorpusCommand::Repair",
    "CorpusCommand::ValidateCards",
    "EvalAction::SearchQuality",
    "ExtractTarget::Agy",
    "ExtractTarget::All",
    "ExtractTarget::Claude",
    "ExtractTarget::Codex",
    "ExtractTarget::Copilot",
    "ExtractTarget::Cursor",
    "ExtractTarget::Gemini",
    "ExtractTarget::Grok",
    "ExtractTarget::Junie",
    "ExtractTarget::Kimi",
    "ExtractTarget::Omp",
    "ResultsCommand::Collect",
    "SessionsCommand::List",
    "SessionsCommand::Report",
    "SessionsCommand::Show",
];

const CONTROL_PLANE_NESTED_SUBCOMMANDS: &[&str] = &[
    "CatalogAction::Rebuild",
    "CatalogAction::Refresh",
    "CatalogAction::Resolve",
    "CatalogAction::Status",
    "ConfigAction::Init",
    "ConfigAction::Inspect",
    "ConfigAction::Show",
    "IndexAction::Derive",
    "IndexAction::Status",
    "SessionsCommand::Current",
    "SourcesCommands::Protect",
];

const VISIBILITY_GATED_MCP_TOOLS: &[&str] = &[
    "aicx_continuity",
    "aicx_intents",
    "aicx_rank",
    "aicx_read",
    "aicx_search",
    "aicx_session",
    "aicx_sessions",
    "aicx_steer",
];

const CONTROL_PLANE_MCP_TOOLS: &[&str] = &["aicx_index_status"];

const VISIBILITY_POLICY_CONSUMERS: &[&str] = &[
    "src/dashboard_server/browse.rs",
    "src/extraction/mod.rs",
    "src/legacy_archive.rs",
    "src/main.rs",
    "src/mcp_session.rs",
    "src/overlay/cache.rs",
    "src/source_index.rs",
    "src/utterances.rs",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn parse_enum_variants_from_lines(lines: &[&str], start_idx: usize) -> BTreeSet<String> {
    let mut depth: i32 = 0;
    let mut variants = BTreeSet::new();
    for line in &lines[start_idx..] {
        if depth == 0 {
            if line.contains('{') {
                depth = 1;
            }
            continue;
        }
        if depth == 1 {
            let trimmed = line.trim_start();
            let indent = line.len() - trimmed.len();
            if indent == 4 {
                let ident: String = trimmed
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if ident
                    .chars()
                    .next()
                    .is_some_and(|first| first.is_ascii_uppercase())
                {
                    variants.insert(ident);
                }
            }
        }
        for ch in line.chars() {
            match ch {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
        }
        if depth == 0 {
            break;
        }
    }
    variants
}

fn parse_enum_name(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let after_enum = if let Some(rest) = trimmed.strip_prefix("enum ") {
        rest
    } else if let Some(pos) = trimmed.find(" enum ") {
        &trimmed[pos + " enum ".len()..]
    } else {
        return None;
    };
    let name: String = after_enum
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() { None } else { Some(name) }
}

/// Discover every `#[derive(... Subcommand ...)]` enum in `source` (excluding
/// `#[cfg(test)]` blocks) and return `(EnumName, VariantName)` pairs.
fn parse_subcommand_enums(source: &str) -> BTreeSet<(String, String)> {
    let prod = production_code_before_cfg_test(source);
    let lines: Vec<&str> = prod.lines().collect();
    let mut discovered = BTreeSet::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if !trimmed.starts_with("#[derive(") || !trimmed.contains("Subcommand") {
            continue;
        }
        for (offset, candidate) in lines.iter().skip(idx + 1).take(6).enumerate() {
            if let Some(enum_name) = parse_enum_name(candidate) {
                for variant in parse_enum_variants_from_lines(&lines, idx + 1 + offset) {
                    discovered.insert((enum_name.clone(), variant));
                }
                break;
            }
        }
    }
    discovered
}

fn parse_commands_enum_variants(cli_rs: &str) -> BTreeSet<String> {
    parse_subcommand_enums(cli_rs)
        .into_iter()
        .filter_map(|(enum_name, variant)| (enum_name == "Commands").then_some(variant))
        .collect()
}

fn parse_mcp_tool_names(mcp_rs: &str) -> BTreeSet<String> {
    let mut tools = BTreeSet::new();
    let lines: Vec<&str> = mcp_rs.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        if !line.trim_start().starts_with("#[tool(") {
            continue;
        }
        for candidate in lines.iter().skip(idx).take(5) {
            if let Some(pos) = candidate.find("name = \"") {
                let rest = &candidate[pos + "name = \"".len()..];
                if let Some(end) = rest.find('"') {
                    tools.insert(rest[..end].to_string());
                    break;
                }
            }
        }
    }
    tools
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn production_code_before_cfg_test(source: &str) -> String {
    // Strip `#[cfg(test)]` items (modules or single functions) while keeping
    // all production code even if a file contains an inline `#[cfg(test)]`
    // helper before later production functions.
    let mut out = String::with_capacity(source.len());
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim() == "#[cfg(test)]" {
            i += 1;
            // Skip attributes/signature until opening brace or semicolon.
            let mut depth = 0i32;
            let mut saw_brace = false;
            while i < lines.len() {
                let line = lines[i];
                for ch in line.chars() {
                    match ch {
                        '{' => {
                            depth += 1;
                            saw_brace = true;
                        }
                        '}' => depth -= 1,
                        _ => {}
                    }
                }
                i += 1;
                if saw_brace && depth <= 0 {
                    break;
                }
                if !saw_brace && line.trim_end().ends_with(';') {
                    break;
                }
            }
            continue;
        }
        out.push_str(lines[i]);
        out.push('\n');
        i += 1;
    }
    out
}

#[test]
fn every_cli_command_is_classified_for_visibility_gate() {
    let cli_source =
        fs::read_to_string(repo_root().join("src/main/cli.rs")).expect("read src/main/cli.rs");
    let discovered = parse_commands_enum_variants(&cli_source);
    assert!(
        !discovered.is_empty(),
        "failed to parse Commands enum variants from src/main/cli.rs"
    );

    let read_or_export: BTreeSet<String> = READ_OR_EXPORT_CLI_COMMANDS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let control_plane: BTreeSet<String> = CONTROL_PLANE_CLI_COMMANDS
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    let overlap: Vec<_> = read_or_export.intersection(&control_plane).collect();
    assert!(
        overlap.is_empty(),
        "CLI commands cannot be in both read/export and control-plane sets: {overlap:?}"
    );

    let mut classified = read_or_export;
    classified.extend(control_plane);

    let unclassified: Vec<_> = discovered.difference(&classified).collect();
    let stale: Vec<_> = classified.difference(&discovered).collect();
    assert!(
        unclassified.is_empty(),
        "new CLI command(s) added without visibility-gate audit: {unclassified:?}. \
         Route corpus reads/exports through `aicx::visibility::VisibilityPolicy` and register \
         each command in tests/visibility_gate_audit.rs."
    );
    assert!(
        stale.is_empty(),
        "removed CLI command(s) still listed in tests/visibility_gate_audit.rs: {stale:?}"
    );
}

#[test]
fn every_nested_cli_subcommand_is_classified_for_visibility_gate() {
    let root = repo_root();
    let mut rs_files = Vec::new();
    collect_rs_files(&root.join("src"), &mut rs_files);

    let mut discovered = BTreeSet::new();
    for path in rs_files {
        if path.file_name().and_then(|n| n.to_str()) == Some("tests.rs") {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read rust source");
        for (enum_name, variant) in parse_subcommand_enums(&content) {
            if enum_name != "Commands" {
                discovered.insert(format!("{enum_name}::{variant}"));
            }
        }
    }
    assert!(
        !discovered.is_empty(),
        "failed to discover nested #[derive(Subcommand)] enums under src/"
    );

    let read_or_export: BTreeSet<String> = READ_OR_EXPORT_NESTED_SUBCOMMANDS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let control_plane: BTreeSet<String> = CONTROL_PLANE_NESTED_SUBCOMMANDS
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    let overlap: Vec<_> = read_or_export.intersection(&control_plane).collect();
    assert!(
        overlap.is_empty(),
        "nested CLI subcommands cannot be in both read/export and control-plane sets: {overlap:?}"
    );

    let mut classified = read_or_export;
    classified.extend(control_plane);

    let unclassified: Vec<_> = discovered.difference(&classified).collect();
    let stale: Vec<_> = classified.difference(&discovered).collect();
    assert!(
        unclassified.is_empty(),
        "new nested CLI subcommand(s) added without visibility-gate audit: {unclassified:?}. \
         Route corpus reads/exports through `aicx::visibility::VisibilityPolicy` and register \
         each nested subcommand in tests/visibility_gate_audit.rs."
    );
    assert!(
        stale.is_empty(),
        "removed nested CLI subcommand(s) still listed in tests/visibility_gate_audit.rs: {stale:?}"
    );

    // Regression proof: a newly added nested variant (e.g., on SessionsCommand)
    // is discovered by the parser and would fail the classification check above.
    let synthetic = r#"
#[derive(Debug, Subcommand)]
pub(crate) enum SessionsCommand {
    List,
    Dump,
}
"#;
    let parsed = parse_subcommand_enums(synthetic);
    assert!(parsed.contains(&("SessionsCommand".to_string(), "Dump".to_string())));
    assert!(!classified.contains("SessionsCommand::Dump"));
}

#[test]
fn every_mcp_tool_is_classified_for_visibility_gate() {
    let mcp_source = fs::read_to_string(repo_root().join("src/mcp.rs")).expect("read src/mcp.rs");
    let discovered = parse_mcp_tool_names(&mcp_source);
    assert!(
        !discovered.is_empty(),
        "failed to parse #[tool] entries from src/mcp.rs"
    );

    let gated: BTreeSet<String> = VISIBILITY_GATED_MCP_TOOLS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let control: BTreeSet<String> = CONTROL_PLANE_MCP_TOOLS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut classified = gated;
    classified.extend(control);

    let unclassified: Vec<_> = discovered.difference(&classified).collect();
    let stale: Vec<_> = classified.difference(&discovered).collect();
    assert!(
        unclassified.is_empty(),
        "new MCP tool(s) added without visibility-gate audit: {unclassified:?}. \
         Route corpus reads through `aicx::visibility::VisibilityPolicy` and register the tool \
         in tests/visibility_gate_audit.rs."
    );
    assert!(
        stale.is_empty(),
        "removed MCP tool(s) still listed in tests/visibility_gate_audit.rs: {stale:?}"
    );
}

#[test]
fn all_read_and_export_modules_route_through_visibility_policy_without_fail_open_swallows() {
    let root = repo_root();
    for rel in VISIBILITY_POLICY_CONSUMERS {
        let content = fs::read_to_string(root.join(rel))
            .unwrap_or_else(|e| panic!("failed to read {rel}: {e}"));
        let prod = production_code_before_cfg_test(&content);
        assert!(
            prod.contains("VisibilityPolicy::load_"),
            "{rel} must load `.aicxignore` via `VisibilityPolicy::load_*`"
        );
    }

    let policy_loaders = [
        "VisibilityPolicy::load_",
        "load_ignore_matcher_at",
        "load_repo_path_ignore",
        "load_active_repo_path_ignore",
    ];
    let fail_open_patterns = [".ok()", ".unwrap_or", "let Ok("];

    let mut rs_files = Vec::new();
    collect_rs_files(&root.join("src"), &mut rs_files);

    let mut violations = Vec::new();
    for path in rs_files {
        if path.file_name().and_then(|n| n.to_str()) == Some("tests.rs") {
            continue;
        }
        let content = fs::read_to_string(&path).expect("read rust source");
        let prod = production_code_before_cfg_test(&content);
        let lines: Vec<&str> = prod.lines().collect();
        for (idx, line) in lines.iter().enumerate() {
            if !policy_loaders.iter().any(|loader| line.contains(loader)) {
                continue;
            }
            // Skip function definitions (`pub fn load_*`) and imports (`use ...`).
            let trimmed = line.trim_start();
            if trimmed.starts_with("pub fn ")
                || trimmed.starts_with("fn ")
                || trimmed.starts_with("use ")
            {
                continue;
            }
            // Inspect only the single statement containing the policy load call
            // (up to its terminating `;`), so unrelated `.unwrap_or` calls on
            // adjacent lines (e.g., `os_user_home().unwrap_or_else(...)`) do
            // not false-positive while multi-line `load_...(\n...\n).ok();`
            // IS caught.
            let mut stmt = String::new();
            for candidate in lines.iter().skip(idx).take(6) {
                stmt.push(' ');
                stmt.push_str(candidate.trim());
                if candidate.contains(';') {
                    break;
                }
            }
            if fail_open_patterns.iter().any(|pat| stmt.contains(pat)) {
                let rel = path.strip_prefix(&root).unwrap_or(&path);
                violations.push(format!("{}:{}: {}", rel.display(), idx + 1, line.trim()));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "production policy load must fail closed, never swallow errors into 'no rules':\n{}",
        violations.join("\n")
    );
}

fn write_codex_rollout(
    home: &Path,
    sid: &str,
    baseline_cwd: &Path,
    turns: &[(&Path, &str, &str)],
) -> PathBuf {
    let now = Utc::now() - Duration::minutes(5);
    let dir = home
        .join(".codex/sessions")
        .join(now.format("%Y/%m/%d").to_string());
    fs::create_dir_all(&dir).expect("create codex sessions dir");
    let path = dir.join(format!(
        "rollout-{}-{sid}.jsonl",
        now.format("%Y-%m-%dT%H-%M-%S")
    ));

    let mut lines = Vec::new();
    let mut seq = 0i64;
    let mut push = |payload: serde_json::Value| {
        let ts = (now + Duration::seconds(seq)).to_rfc3339();
        seq += 1;
        let mut obj = payload;
        obj["timestamp"] = serde_json::Value::String(ts);
        lines.push(obj.to_string());
    };

    push(serde_json::json!({
        "type": "session_meta",
        "payload": {
            "id": sid,
            "cwd": baseline_cwd.display().to_string(),
        }
    }));

    for (cwd, user_text, assistant_text) in turns {
        fs::create_dir_all(cwd.join(".git")).expect("create .git marker");
        push(serde_json::json!({
            "type": "turn_context",
            "payload": { "cwd": cwd.display().to_string() }
        }));
        push(serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": user_text }]
            }
        }));
        push(serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": assistant_text }]
            }
        }));
    }

    fs::write(&path, format!("{}\n", lines.join("\n"))).expect("write rollout");
    path
}

#[test]
fn export_cli_enforces_visibility_policy_for_hidden_and_mixed_sessions() {
    let tmp = SandboxDir::new("aicx-visibility-audit");
    let home = tmp.path().to_path_buf();
    let store = home.join(".aicx");
    fs::create_dir_all(&store).expect("create store");

    let public_repo = home.join("work/meadow");
    let private_repo = home.join("work/vault");
    fs::create_dir_all(&public_repo).expect("public repo");
    fs::create_dir_all(&private_repo).expect("private repo");

    let hidden_sid = "aaaa1111-2222-4333-8444-555555555555";
    let mixed_sid = "bbbb1111-2222-4333-8444-555555555555";

    let hidden_file = write_codex_rollout(
        &home,
        hidden_sid,
        &private_repo,
        &[(&private_repo, "hidden prompt aurora", "hidden reply aurora")],
    );
    let _mixed_file = write_codex_rollout(
        &home,
        mixed_sid,
        &public_repo,
        &[
            (&public_repo, "public prompt cedar", "public reply cedar"),
            (
                &private_repo,
                "secret prompt obsidian",
                "secret reply obsidian",
            ),
        ],
    );

    fs::write(
        store.join(".aicxignore"),
        format!("{}\n", private_repo.display()),
    )
    .expect("write .aicxignore");

    let bin = env!("CARGO_BIN_EXE_aicx");
    let run_aicx = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .current_dir(&home)
            .env("HOME", &home)
            .env("AICX_HOME", &store)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("AICX_ALLOW_TMP", "1")
            .env("AICX_ONBOARDING_NO_OPEN", "1")
            .env("AICX_NO_MUTATION_WARN", "1")
            .output()
            .expect("run aicx")
    };

    // 1. Direct --session extract on hidden session refuses with .aicxignore guidance and writes no file.
    let session_out = home.join("hidden-session.md");
    let out = run_aicx(&[
        "extract",
        "codex",
        "--session",
        hidden_sid,
        "-o",
        session_out.to_str().unwrap(),
    ]);
    assert!(!out.status.success(), "hidden --session must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(".aicxignore"),
        "stderr missing .aicxignore: {stderr}"
    );
    assert!(
        stderr.to_lowercase().contains("remove") || stderr.to_lowercase().contains("edit"),
        "stderr missing adjustment guidance: {stderr}"
    );
    assert!(
        !session_out.exists(),
        "hidden --session must not write output file"
    );

    // 2. Direct --file extract on hidden file refuses and writes no file.
    let file_out = home.join("hidden-file.md");
    let out = run_aicx(&[
        "extract",
        "codex",
        "--file",
        hidden_file.to_str().unwrap(),
        "-o",
        file_out.to_str().unwrap(),
    ]);
    assert!(!out.status.success(), "hidden --file must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(".aicxignore"),
        "stderr missing .aicxignore: {stderr}"
    );
    assert!(
        !file_out.exists(),
        "hidden --file must not write output file"
    );

    // 3. Direct --session --brief on hidden session refuses and writes no file.
    let brief_out = home.join("hidden-brief.md");
    let out = run_aicx(&[
        "extract",
        "codex",
        "--session",
        hidden_sid,
        "--brief",
        "-o",
        brief_out.to_str().unwrap(),
    ]);
    assert!(!out.status.success(), "hidden --brief must fail");
    assert!(
        !brief_out.exists(),
        "hidden --brief must not write output file"
    );

    // 4. Batch `conversations` skips hidden session (count only, no hidden names) and keeps public turns of mixed session.
    let conv_dir = home.join("conv-out");
    let out = run_aicx(&[
        "conversations",
        "--agent",
        "codex",
        "-H",
        "24",
        "--out-dir",
        conv_dir.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "conversations failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let combined_diag = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined_diag.contains("skipped 1 session(s) excluded by .aicxignore"),
        "expected skipped-count notice: {combined_diag}"
    );
    assert!(
        !combined_diag.contains(hidden_sid) && !combined_diag.contains("vault"),
        "batch diagnostics leaked hidden identity: {combined_diag}"
    );

    fn collect_text_files(dir: &Path, out: &mut String) {
        for entry in fs::read_dir(dir).expect("read conv_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                collect_text_files(&path, out);
            } else if path.is_file() {
                out.push_str(&fs::read_to_string(&path).expect("read export"));
                out.push('\n');
            }
        }
    }

    let mut exported = String::new();
    collect_text_files(&conv_dir, &mut exported);
    assert!(
        exported.contains("public prompt cedar"),
        "mixed session public turn missing from conversations export"
    );
    assert!(
        !exported.contains("aurora") && !exported.contains("obsidian"),
        "hidden turns leaked into conversations export"
    );
}
