#![allow(unused_imports)]
use super::*;
use crate::extraction::UNPROTECTED_SOURCE_WARNING;
use crate::importers::codescribe::{CODESCRIBE_AGENT, transcriptions_roots};
use crate::importers::{discover_codescribe_transcripts, discover_operator_markdown};

const JUNIE_EVENTS_FILENAME: &str = "events.jsonl";
const KIMI_WIRE_FILENAME: &str = "wire.jsonl";

fn is_gemini_session_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext, "json" | "jsonl"))
}

fn is_copilot_session_file(path: &Path) -> bool {
    crate::session_catalog::is_copilot_source_file(path)
}

fn source_root_for_protection(path: &Path) -> PathBuf {
    if path.is_file() {
        path.parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    }
}

fn discover_protecting_git_root(path: &Path, home: &Path) -> Option<PathBuf> {
    let source_root = source_root_for_protection(path);
    let mut current = Some(source_root.as_path());

    while let Some(candidate) = current {
        if candidate.join(".git").is_dir() {
            return Some(candidate.to_path_buf());
        }
        if candidate == home {
            break;
        }
        current = candidate.parent();
    }

    None
}

fn git_remote_lines(root: &Path) -> Vec<String> {
    let Ok(output) = crate::git_env::git_command_isolated()
        .args(["-C"])
        .arg(root)
        .args(["remote", "-v"])
        .output()
    else {
        return Vec::new();
    };

    if !output.status.success() {
        return Vec::new();
    }

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn source_info(
    home: &Path,
    agent: impl Into<String>,
    path: PathBuf,
    sessions: usize,
    size_bytes: u64,
) -> SourceInfo {
    let protection_root = discover_protecting_git_root(&path, home);
    let git_remotes = protection_root
        .as_deref()
        .map(git_remote_lines)
        .unwrap_or_default();
    let protected_by_git = protection_root.is_some();

    SourceInfo {
        agent: agent.into(),
        path,
        sessions,
        size_bytes,
        protected_by_git,
        protection_backend: if protected_by_git {
            "git-local".to_string()
        } else {
            "none".to_string()
        },
        protection_root,
        git_remote_count: git_remotes.len(),
        git_remotes,
        protection_warning: (!protected_by_git).then(|| UNPROTECTED_SOURCE_WARNING.to_string()),
    }
}

/// List available sources with session counts, sizes, and read-only protection status.
pub fn list_available_sources() -> Result<Vec<SourceInfo>> {
    let home = crate::source_path::discovery_home().context("No source home")?;
    let mut sources: Vec<SourceInfo> = Vec::new();

    // Claude
    let claude_dir = home.join(".claude").join("projects");
    if claude_dir.exists() && claude_dir.is_dir() {
        for dir_entry in fs::read_dir(&claude_dir)? {
            let dir_entry = dir_entry?;
            let path = dir_entry.path();
            if !path.is_dir() {
                continue;
            }

            let mut session_count = 0usize;
            let mut total_size = 0u64;

            for file_entry in fs::read_dir(&path)? {
                let file_entry = file_entry?;
                let fp = file_entry.path();
                if fp.extension().is_some_and(|e| e == "jsonl") {
                    session_count += 1;
                    if let Ok(meta) = fs::metadata(&fp) {
                        total_size += meta.len();
                    }
                }
            }

            if session_count > 0 {
                sources.push(source_info(
                    &home,
                    "claude",
                    path,
                    session_count,
                    total_size,
                ));
            }
        }
    }

    // Claude history.jsonl
    let claude_history = home.join(".claude").join("history.jsonl");
    if claude_history.exists() {
        let size = fs::metadata(&claude_history).map(|m| m.len()).unwrap_or(0);
        sources.push(source_info(
            &home,
            "claude-history",
            claude_history,
            1,
            size,
        ));
    }

    // Codex sessions: ~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl
    let codex_sessions_dir = home.join(".codex").join("sessions");
    if codex_sessions_dir.exists() && codex_sessions_dir.is_dir() {
        let files = walk_jsonl_files(&codex_sessions_dir);
        let total_size: u64 = files
            .iter()
            .filter_map(|f| fs::metadata(f).ok())
            .map(|m| m.len())
            .sum();
        if !files.is_empty() {
            sources.push(source_info(
                &home,
                "codex-sessions",
                codex_sessions_dir,
                files.len(),
                total_size,
            ));
        }
    }

    // Grok (Codex v1/responses format): ~/.grok/sessions/<project>/<session-uuid>/*.jsonl
    // and also check projects/ for any additional transcripts
    let grok_sessions_dir = home.join(".grok").join("sessions");
    if grok_sessions_dir.exists() && grok_sessions_dir.is_dir() {
        let files = walk_jsonl_files(&grok_sessions_dir);
        let total_size: u64 = files
            .iter()
            .filter_map(|f| fs::metadata(f).ok())
            .map(|m| m.len())
            .sum();
        if !files.is_empty() {
            sources.push(source_info(
                &home,
                "grok-sessions",
                grok_sessions_dir,
                files.len(),
                total_size,
            ));
        }
    }
    // Also surface the projects dir if it has data (Grok stores per-project session dirs under it too)
    let grok_projects_dir = home.join(".grok").join("projects");
    if grok_projects_dir.exists() && grok_projects_dir.is_dir() {
        let files = walk_jsonl_files(&grok_projects_dir);
        let total_size: u64 = files
            .iter()
            .filter_map(|f| fs::metadata(f).ok())
            .map(|m| m.len())
            .sum();
        if !files.is_empty() {
            sources.push(source_info(
                &home,
                "grok-projects",
                grok_projects_dir,
                files.len(),
                total_size,
            ));
        }
    }

    // Gemini CLI: ~/.gemini/tmp/<projectHash>/chats/session-*.json[l]
    let gemini_tmp = home.join(".gemini").join("tmp");
    if gemini_tmp.exists() && gemini_tmp.is_dir() {
        for project_entry in fs::read_dir(&gemini_tmp)? {
            let project_entry = project_entry?;
            let project_path = project_entry.path();

            if !project_path.is_dir() {
                continue;
            }

            let chats_dir = project_path.join("chats");
            if !chats_dir.exists() || !chats_dir.is_dir() {
                continue;
            }

            let mut session_count = 0usize;
            let mut total_size = 0u64;

            for file_entry in fs::read_dir(&chats_dir)? {
                let file_entry = file_entry?;
                let fp = file_entry.path();
                if is_gemini_session_file(&fp) {
                    session_count += 1;
                    if let Ok(meta) = fs::metadata(&fp) {
                        total_size += meta.len();
                    }
                }
            }

            if session_count > 0 {
                sources.push(source_info(
                    &home,
                    "gemini",
                    project_path,
                    session_count,
                    total_size,
                ));
            }
        }
    }

    // Junie sessions: ~/.junie/sessions/session-*/events.jsonl
    let junie_sessions = home.join(".junie").join("sessions");
    if junie_sessions.exists() && junie_sessions.is_dir() {
        let files: Vec<PathBuf> = walk_jsonl_files(&junie_sessions)
            .into_iter()
            .filter(|path| {
                path.file_name().and_then(|name| name.to_str()) == Some(JUNIE_EVENTS_FILENAME)
            })
            .collect();
        let total_size: u64 = files
            .iter()
            .filter_map(|file| fs::metadata(file).ok())
            .map(|metadata| metadata.len())
            .sum();
        if !files.is_empty() {
            sources.push(source_info(
                &home,
                "junie",
                junie_sessions,
                files.len(),
                total_size,
            ));
        }
    }

    // Kimi sessions: ~/.kimi-code/sessions/wd_*/session_*/agents/*/wire.jsonl
    let kimi_sessions = home.join(".kimi-code").join("sessions");
    if kimi_sessions.exists() && kimi_sessions.is_dir() {
        let files: Vec<PathBuf> = walk_jsonl_files(&kimi_sessions)
            .into_iter()
            .filter(|path| {
                path.file_name().and_then(|name| name.to_str()) == Some(KIMI_WIRE_FILENAME)
            })
            .collect();
        let total_size: u64 = files
            .iter()
            .filter_map(|file| fs::metadata(file).ok())
            .map(|metadata| metadata.len())
            .sum();
        if !files.is_empty() {
            sources.push(source_info(
                &home,
                "kimi",
                kimi_sessions,
                files.len(),
                total_size,
            ));
        }
    }

    // Cursor transcripts: ~/.cursor/projects/<slug>/agent-transcripts/<uuid>/<uuid>.jsonl
    let cursor_projects = home.join(".cursor").join("projects");
    if cursor_projects.exists() && cursor_projects.is_dir() {
        let files: Vec<PathBuf> = walk_jsonl_files(&cursor_projects)
            .into_iter()
            .filter(|path| {
                let in_transcripts = path
                    .ancestors()
                    .nth(2)
                    .and_then(|dir| dir.file_name())
                    .and_then(|name| name.to_str())
                    == Some("agent-transcripts");
                // Same admission contract as the catalog: the file stem must
                // be the session dir's UUID, or mirrored state files like
                // metadata/metadata.jsonl would count as Cursor sessions.
                let stem_owns_uuid_dir = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .zip(
                        path.parent()
                            .and_then(|dir| dir.file_name())
                            .and_then(|name| name.to_str()),
                    )
                    .is_some_and(|(stem, dir)| stem == dir && is_uuid(stem));
                in_transcripts && stem_owns_uuid_dir
            })
            .collect();
        let total_size: u64 = files
            .iter()
            .filter_map(|file| fs::metadata(file).ok())
            .map(|metadata| metadata.len())
            .sum();
        if !files.is_empty() {
            sources.push(source_info(
                &home,
                "cursor",
                cursor_projects,
                files.len(),
                total_size,
            ));
        }
    }

    // Copilot CLI: usage telemetry at ~/.copilot/events.jsonl is excluded.
    let copilot_sessions = crate::session_catalog::copilot_session_root(&home);
    if copilot_sessions.try_exists()? {
        anyhow::ensure!(
            copilot_sessions.is_dir(),
            "copilot session root is not a directory: {}",
            copilot_sessions.display()
        );
        // Admission is deliberately direct: nested checkpoints, rewind data
        // and tool-created events files are not additional conversations.
        let mut count = 0usize;
        let mut size = 0u64;
        for entry in fs::read_dir(&copilot_sessions)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let events = entry.path().join("events.jsonl");
            if !is_copilot_session_file(&events) {
                continue;
            }
            match fs::symlink_metadata(&events) {
                Ok(metadata) if metadata.is_file() => {
                    count += 1;
                    size += metadata.len();
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("cannot inspect copilot source {}", events.display())
                    });
                }
            }
        }
        if count > 0 {
            sources.push(source_info(&home, "copilot", copilot_sessions, count, size));
        }
    }

    // oh-my-pi and upstream pi share one agent. Nested tool-log directories
    // are not sessions; catalog admission is the only filter.
    for root in crate::session_catalog::omp_session_roots(&home) {
        let present = match root.try_exists() {
            Ok(value) => value,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("cannot inspect omp session root {}", root.display())
                });
            }
        };
        if !present {
            continue;
        }
        anyhow::ensure!(
            root.is_dir(),
            "omp session root is not a directory: {}",
            root.display()
        );
        let catalog = crate::session_catalog::SessionCatalog::new(
            crate::session_catalog::AgentKind::Omp,
            &root,
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        let scanned = catalog
            .scan_with_stats()
            .result
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        if scanned.is_empty() {
            continue;
        }
        let mut size = 0u64;
        for source in &scanned {
            match fs::symlink_metadata(&source.path) {
                Ok(metadata) if metadata.is_file() => size += metadata.len(),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("cannot inspect omp source {}", source.path.display())
                    });
                }
            }
        }
        sources.push(source_info(&home, "omp", root, scanned.len(), size));
    }

    for root in crate::session_catalog::agy_session_roots(&home) {
        let present = match root.try_exists() {
            Ok(value) => value,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("cannot inspect agy session root {}", root.display())
                });
            }
        };
        if !present {
            continue;
        }
        anyhow::ensure!(
            root.is_dir(),
            "agy session root is not a directory: {}",
            root.display()
        );
        let catalog = crate::session_catalog::SessionCatalog::new(
            crate::session_catalog::AgentKind::Agy,
            &root,
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        let scanned = catalog
            .scan_with_stats()
            .result
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        if scanned.is_empty() {
            continue;
        }
        let mut size = 0u64;
        for source in &scanned {
            match fs::symlink_metadata(&source.path) {
                Ok(metadata) if metadata.is_file() => size += metadata.len(),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("cannot inspect agy source {}", source.path.display())
                    });
                }
            }
        }
        sources.push(source_info(&home, "agy", root, scanned.len(), size));
    }

    // Codescribe transcripts: ~/.x9bus/transcriptions and the pre-rename
    // ~/.codescribe/transcriptions, YYYY-MM-DD/*.{txt,md,json}; one row per root.
    let codescribe_transcripts = discover_codescribe_transcripts(&home);
    for root in transcriptions_roots(&home) {
        let under_root: Vec<_> = codescribe_transcripts
            .iter()
            .filter(|transcript| transcript.path.starts_with(&root))
            .collect();
        if under_root.is_empty() {
            continue;
        }
        let total_size: u64 = under_root
            .iter()
            .filter_map(|transcript| fs::metadata(&transcript.path).ok())
            .map(|metadata| metadata.len())
            .sum();
        sources.push(source_info(
            &home,
            CODESCRIBE_AGENT,
            root,
            under_root.len(),
            total_size,
        ));
    }

    // Operator markdown: ~/Downloads/*.md and ~/.vibecrafted/inbox/*.md
    let operator_markdown = discover_operator_markdown(&home);
    if !operator_markdown.is_empty() {
        let total_size: u64 = operator_markdown
            .iter()
            .filter_map(|document| fs::metadata(&document.path).ok())
            .map(|metadata| metadata.len())
            .sum();
        sources.push(source_info(
            &home,
            "operator-md",
            home.join("Downloads"),
            operator_markdown.len(),
            total_size,
        ));
    }

    Ok(sources)
}

#[cfg(test)]
mod copilot_tests {
    use super::*;

    #[test]
    fn copilot_source_listing_shape_excludes_metrics_and_nested_artifacts() {
        let root = Path::new("/home/user/.copilot/session-state");
        let id = "12345678-1234-1234-1234-123456789abc";
        assert!(is_copilot_session_file(&root.join(id).join("events.jsonl")));
        assert!(!is_copilot_session_file(Path::new(
            "/home/user/.copilot/events.jsonl"
        )));
        assert!(!is_copilot_session_file(
            &root
                .join(id)
                .join("checkpoints")
                .join(id)
                .join("events.jsonl")
        ));
        assert!(!is_copilot_session_file(&root.join(id).join("tool.jsonl")));
        assert!(!is_copilot_session_file(
            &root.join(".metadata").join("events.jsonl")
        ));
        assert!(is_copilot_session_file(
            &root.join("user-123-task-456").join("events.jsonl")
        ));
    }
}

#[cfg(test)]
mod omp_tests {
    use super::*;

    #[test]
    fn omp_and_pi_session_files_are_listed_and_nested_tool_logs_are_not() {
        let id = "01999999-aaaa-7666-8666-111111111111";
        let stem = format!("2026-10-21T12-00-00-000Z_{id}");
        let omp =
            Path::new("/home/user/.omp/agent/sessions/--fixture--").join(format!("{stem}.jsonl"));
        assert!(crate::session_catalog::is_omp_source_file(&omp));
        let nested = Path::new("/home/user/.omp/agent/sessions/--fixture--")
            .join(&stem)
            .join("1.bash.log");
        assert!(!crate::session_catalog::is_omp_source_file(&nested));
        let pi =
            Path::new("/home/user/.pi/agent/sessions/--fixture--").join(format!("{stem}.jsonl"));
        assert!(crate::session_catalog::is_omp_source_file(&pi));
        let loose = Path::new("/home/user/.omp/agent/sessions").join(format!("{stem}.jsonl"));
        assert!(!crate::session_catalog::is_omp_source_file(&loose));
    }
}
