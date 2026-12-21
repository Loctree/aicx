// Vibecrafted with AI Agents by Vetcoders (c)2024-2026 LibraxisAI
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use aicx_retrieve::{
    ChunkRef, FilterSet, LexicalIndex, LexicalQuery, TANTIVY_INDEX_DIR, TANTIVY_SCHEMA_VERSION,
    TantivyAdapter,
};
use serde_json::json;
use tempfile::TempDir;

fn chunk(id: usize, text: &str, agent: &str) -> ChunkRef {
    ChunkRef {
        id: format!("chunk-{id:03}"),
        source_path: format!("/tmp/source-{id:03}.md"),
        text: text.to_string(),
        metadata: json!({
            "agent": agent,
            "date": "20260515",
            "project": "aicx",
        }),
    }
}

fn query(text: &str, limit: usize) -> LexicalQuery {
    LexicalQuery {
        text: text.to_string(),
        limit,
        filters: FilterSet::default(),
    }
}

fn filter_query(text: &str, limit: usize, key: &str, value: &str) -> LexicalQuery {
    let mut values = BTreeMap::new();
    values.insert(key.to_string(), json!(value));
    LexicalQuery {
        text: text.to_string(),
        limit,
        filters: FilterSet { values },
    }
}

#[test]
fn build_and_query_smoke() {
    let temp = TempDir::new().unwrap();
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    let chunks: Vec<_> = (0..50)
        .map(|i| chunk(i, &format!("foo body text number {i}"), "codex"))
        .collect();

    adapter.build(&chunks).unwrap();
    let hits = adapter.query(&query("foo", 5)).unwrap();

    assert!(!hits.is_empty());
    assert!(temp.path().join(TANTIVY_INDEX_DIR).exists());
}

#[test]
fn existing_reader_never_initializes_a_missing_generation() {
    let temp = TempDir::new().unwrap();
    let missing = temp.path().join("missing");
    assert!(TantivyAdapter::open_existing(missing.clone()).is_err());
    assert!(!missing.exists(), "a reader created a missing generation");

    let mut writer = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    writer
        .build(&[chunk(0, "quartz durable evidence", "codex")])
        .unwrap();
    let expected_commit = writer.commit_id().clone();
    drop(writer);
    let reader = TantivyAdapter::open_existing(temp.path().to_path_buf()).unwrap();
    assert_eq!(reader.commit_id(), &expected_commit);
    assert_eq!(reader.query(&query("quartz", 2)).unwrap().len(), 1);
    drop(reader);

    fs::remove_file(temp.path().join(TANTIVY_INDEX_DIR).join("meta.json")).unwrap();
    assert!(TantivyAdapter::open_existing(temp.path().to_path_buf()).is_err());
    assert!(
        !temp
            .path()
            .join(TANTIVY_INDEX_DIR)
            .join("meta.json")
            .exists()
    );
}

#[test]
fn filter_pre_pass_limits_hits_to_agent() {
    let temp = TempDir::new().unwrap();
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    let chunks: Vec<_> = (0..50)
        .map(|i| {
            let agent = if i % 2 == 0 { "codex" } else { "claude" };
            chunk(i, "shared foo search body", agent)
        })
        .collect();

    adapter.build(&chunks).unwrap();
    let hits = adapter
        .query(&filter_query("foo", 25, "agent", "codex"))
        .unwrap();

    assert!(!hits.is_empty());
    assert!(
        hits.iter()
            .all(|hit| hit.metadata.get("agent") == Some(&json!("codex")))
    );
}

#[test]
fn commit_id_is_stable_across_noop_queries() {
    let temp = TempDir::new().unwrap();
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    let chunks: Vec<_> = (0..10)
        .map(|i| chunk(i, "stable foo text", "codex"))
        .collect();

    adapter.build(&chunks).unwrap();
    let before = adapter.commit_id().clone();
    adapter.query(&query("foo", 3)).unwrap();
    adapter.query(&query("foo", 3)).unwrap();

    assert_eq!(&before, adapter.commit_id());
}

#[test]
fn commit_id_includes_tantivy_schema_version() {
    let temp = TempDir::new().unwrap();
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    let chunks = vec![chunk(1, "schema versioned foo text", "codex")];

    adapter.build(&chunks).unwrap();

    assert!(
        adapter
            .commit_id()
            .0
            .starts_with(&format!("{TANTIVY_SCHEMA_VERSION}:"))
    );
}

#[test]
fn doc_count_matches_insert_count() {
    let temp = TempDir::new().unwrap();
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    let chunks: Vec<_> = (0..100)
        .map(|i| chunk(i, "counted foo text", "codex"))
        .collect();

    adapter.build(&chunks).unwrap();

    assert_eq!(adapter.doc_count(), 100);
}

#[test]
fn metadata_scan_finds_rare_exact_match_outside_small_top_n() {
    let temp = TempDir::new().unwrap();
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    let mut chunks: Vec<_> = (0..250)
        .map(|i| chunk(i, "metadata-only retrieval body", "codex"))
        .collect();
    chunks[249].metadata["prompt_id"] = json!("prompt-rare-249");
    chunks[249].metadata["run_id"] = json!("run-rare-249");

    adapter.build(&chunks).unwrap();
    let matches = adapter
        .scan_metadata(1, |metadata| {
            metadata.get("prompt_id") == Some(&json!("prompt-rare-249"))
                && metadata.get("run_id") == Some(&json!("run-rare-249"))
        })
        .unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["prompt_id"], "prompt-rare-249");
    assert_eq!(matches[0]["run_id"], "run-rare-249");
    assert!(adapter.scan_metadata(0, |_| true).unwrap().is_empty());
}

#[test]
fn per_field_tokenizer_handles_identifiers_and_stems() {
    let temp = TempDir::new().unwrap();
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    let chunks = vec![chunk(
        1,
        "try_semantic_search returns Vec<QueryHit>",
        "codex",
    )];

    adapter.build(&chunks).unwrap();

    assert!(
        !adapter
            .query(&query("try_semantic_search", 5))
            .unwrap()
            .is_empty()
    );
    assert!(!adapter.query(&query("semantic", 5)).unwrap().is_empty());

    // Tantivy's SimpleTokenizer treats `_` as a separator here, so this prefix
    // currently resolves to the `try` token and is expected to hit.
    assert!(!adapter.query(&query("try_", 5)).unwrap().is_empty());
}

#[test]
fn pl_and_en_stemming_both_hit_mixed_language_body() {
    let temp = TempDir::new().unwrap();
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    let chunks = vec![chunk(
        1,
        "naprawiony auth bug w session middleware",
        "codex",
    )];

    adapter.build(&chunks).unwrap();

    assert!(!adapter.query(&query("napraw", 5)).unwrap().is_empty());
    assert!(!adapter.query(&query("middleware", 5)).unwrap().is_empty());
}

#[test]
fn local_store_self_recall_at_5_when_available() {
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let store = PathBuf::from(home).join(".aicx/store");
    if !store.exists() {
        return;
    }

    let mut paths = Vec::new();
    collect_markdown_files(&store, &mut paths);
    paths.sort();

    let chunks: Vec<_> = paths
        .into_iter()
        .filter_map(|path| chunk_from_store_path(&store, &path).ok())
        .filter(|chunk| deterministic_query_token(&chunk.text).is_some())
        .take(100)
        .collect();
    if chunks.len() < 100 {
        return;
    }

    let temp = TempDir::new().unwrap();
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).unwrap();
    adapter.build(&chunks).unwrap();

    let mut evaluated = 0usize;
    let mut recalled = 0usize;
    for chunk in &chunks {
        let Some(term) = deterministic_query_token(&chunk.text) else {
            continue;
        };
        evaluated += 1;
        let hits = adapter.query(&query(&term, 5)).unwrap();
        if hits.iter().any(|hit| hit.chunk_id == chunk.id) {
            recalled += 1;
        }
    }

    assert!(evaluated >= 70);
    let recall = recalled as f32 / evaluated as f32;
    assert!(
        recall >= 0.7,
        "local store self-recall@5 {recall:.2} below 0.70 ({recalled}/{evaluated})"
    );
}

fn collect_markdown_files(dir: &Path, paths: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_markdown_files(&path, paths);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            paths.push(path);
        }
    }
}

fn chunk_from_store_path(store: &Path, path: &Path) -> std::io::Result<ChunkRef> {
    let text = fs::read_to_string(path)?;
    let relative = path.strip_prefix(store).unwrap_or(path);
    let mut components = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str());
    let owner = components.next().unwrap_or("unknown");
    let repo = components.next().unwrap_or("unknown");
    let agent = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or("unknown");

    Ok(ChunkRef {
        id: relative.to_string_lossy().to_string(),
        source_path: path.to_string_lossy().to_string(),
        text,
        metadata: json!({
            "agent": agent,
            "date": "unknown",
            "project": format!("{owner}/{repo}"),
        }),
    })
}

fn deterministic_query_token(text: &str) -> Option<String> {
    const STOPWORDS: &[&str] = &[
        "assistant",
        "because",
        "codex",
        "content",
        "context",
        "message",
        "system",
        "thinking",
        "user",
    ];

    text.split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
        .filter_map(|token| {
            let token = token.trim_matches('_').to_lowercase();
            if token.len() >= 8 && !STOPWORDS.contains(&token.as_str()) {
                Some(token)
            } else {
                None
            }
        })
        .max_by_key(|token| token.len())
}

/// `scan_chunks` must return the stored body, not just metadata.
///
/// This is the contract `aicx intents` relies on to stop re-parsing original
/// transcripts: the canonical extract is already committed to the index, so a
/// classifier can read it back verbatim. A metadata-only scan would force the
/// caller back onto the source files and undo the whole point.
#[test]
fn scan_chunks_returns_stored_bodies_and_honors_the_predicate() {
    let temp = TempDir::new().expect("create temp index dir");
    let mut adapter = TantivyAdapter::new(temp.path().to_path_buf()).expect("open adapter");
    adapter
        .build(&[
            chunk(
                1,
                "decision: keep the lexical index authoritative",
                "claude",
            ),
            chunk(2, "unrelated chatter from another agent", "codex"),
        ])
        .expect("build index");

    let claude_only = adapter
        .scan_chunks(usize::MAX, |metadata| {
            metadata.get("agent").and_then(|value| value.as_str()) == Some("claude")
        })
        .expect("scan chunks");

    assert_eq!(
        claude_only.len(),
        1,
        "predicate must exclude the codex chunk; got {claude_only:?}"
    );
    assert!(
        claude_only[0]
            .text
            .contains("keep the lexical index authoritative"),
        "stored body must come back verbatim, got: {:?}",
        claude_only[0].text
    );
    assert_eq!(
        claude_only[0]
            .metadata
            .get("agent")
            .and_then(|value| value.as_str()),
        Some("claude"),
        "metadata must travel with the body"
    );

    let capped = adapter
        .scan_chunks(1, |_| true)
        .expect("scan chunks with a cap");
    assert_eq!(capped.len(), 1, "limit must bound the returned set");
}

#[test]
fn open_existing_never_creates_or_touches_meta_lock_and_refuses_writes() {
    let temp = TempDir::new().expect("create temp index dir");
    let mut writer = TantivyAdapter::new(temp.path().to_path_buf()).expect("open writer");
    writer
        .build(&[chunk(
            0,
            "quartz sandbox readonly verification payload",
            "codex",
        )])
        .expect("build index");
    let expected_commit = writer.commit_id().clone();
    drop(writer);

    let index_dir = temp.path().join(TANTIVY_INDEX_DIR);
    let meta_lock = index_dir.join(".tantivy-meta.lock");
    if meta_lock.exists() {
        fs::remove_file(&meta_lock).expect("remove .tantivy-meta.lock");
    }

    #[cfg(unix)]
    let restored_perms = {
        use std::os::unix::fs::PermissionsExt;
        for entry in fs::read_dir(&index_dir).expect("read index dir") {
            let path = entry.expect("entry").path();
            if path.is_file() {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o444))
                    .expect("chmod file read-only");
            }
        }
        fs::set_permissions(&index_dir, fs::Permissions::from_mode(0o555))
            .expect("chmod dir read-only");
        true
    };

    let reader_res = TantivyAdapter::open_existing(temp.path().to_path_buf());
    let query_res = reader_res.as_ref().map(|reader| {
        (
            reader.commit_id().clone(),
            reader.doc_count(),
            reader.query(&query("quartz", 5)),
            reader.scan_metadata(10, |_| true),
            reader
                .index
                .writer_with_num_threads::<tantivy::TantivyDocument>(1, 15_000_000),
        )
    });
    let lock_created = meta_lock.exists();

    #[cfg(unix)]
    if restored_perms {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&index_dir, fs::Permissions::from_mode(0o755))
            .expect("restore dir perms");
        for entry in fs::read_dir(&index_dir).expect("read index dir") {
            let path = entry.expect("entry").path();
            if path.is_file() {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
                    .expect("restore file perms");
            }
        }
    }

    let (commit_id, doc_count, hits_res, meta_res, writer_attempt) =
        query_res.expect("read-only open_existing must succeed without write access");
    assert_eq!(commit_id, expected_commit);
    assert_eq!(doc_count, 1);
    assert_eq!(hits_res.expect("read-only query").len(), 1);
    assert_eq!(meta_res.expect("read-only scan_metadata").len(), 1);
    assert!(
        !lock_created,
        "read-only open_existing must not create .tantivy-meta.lock"
    );

    let write_err = anyhow::Error::from(
        writer_attempt
            .err()
            .expect("read-only adapter must refuse acquiring an index writer"),
    );
    assert!(
        aicx_retrieve::is_access_denied_error(&write_err),
        "writer refusal must surface as access-denied, got: {write_err:#}"
    );
}

#[test]
fn is_access_denied_error_detects_io_and_tantivy_permission_errors() {
    let io_perm = anyhow::Error::from(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "EPERM on .tantivy-meta.lock",
    ))
    .context("open existing tantivy index");
    assert!(aicx_retrieve::is_access_denied_error(&io_perm));

    let io_rofs = anyhow::Error::from(std::io::Error::new(
        std::io::ErrorKind::ReadOnlyFilesystem,
        "EROFS on sandbox mount",
    ));
    assert!(aicx_retrieve::is_access_denied_error(&io_rofs));

    let tantivy_lock_perm = anyhow::Error::from(tantivy::TantivyError::LockFailure(
        tantivy::directory::error::LockError::wrap_io_error(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Operation not permitted",
        )),
        None,
    ));
    assert!(aicx_retrieve::is_access_denied_error(&tantivy_lock_perm));

    let not_found = anyhow::Error::from(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "missing meta.json",
    ));
    assert!(!aicx_retrieve::is_access_denied_error(&not_found));
}
