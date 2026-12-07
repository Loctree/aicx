//! `aicx index` must never publish credentials that appear in session logs.
//!
//! The extract writers redact (see `secret_redaction_e2e.rs`); this covers the
//! source-driven index, which renders its own per-session documents.
#![cfg(feature = "app")]

use std::path::PathBuf;
use std::sync::Arc;

use aicx::progress::NoopReporter;
use serde_json::json;

fn files_under(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn indexed_documents_search_results_and_disk_artifacts_hold_no_secrets() {
    let root = std::env::temp_dir().join(format!(
        "aicx-index-redaction-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("catalog")).unwrap();
    let previous = std::env::var_os("AICX_HOME");
    unsafe {
        std::env::set_var("AICX_HOME", &root);
    }

    // Synthetic values only; built at runtime so no scanner sees a literal.
    let key = format!("sk-ant-api03-{}", "CANARYKEY".repeat(5));
    let hook = format!("whsec_{}", "canaryhook".repeat(3));
    let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let sid = "00000000-0000-4000-8000-00000000c0de";
    let source = root.join(format!("{sid}.jsonl"));
    let rows = [
        json!({"timestamp":"2026-10-01T10:00:00Z","type":"session_meta","payload":{"id":sid,"cwd":cwd,"timestamp":"2026-10-01T10:00:00Z"}}),
        json!({"timestamp":"2026-10-01T10:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":cwd}}),
        json!({"timestamp":"2026-10-01T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":format!("kanarkowe wdrozenie portalu: uzyj klucza {key}\nexport STRIPE_WEBHOOK_SECRET={hook}\npotem sprawdz kanarkowe logi")}}),
        json!({"timestamp":"2026-10-01T10:00:03Z","type":"event_msg","payload":{"type":"agent_message","message":format!("Decyzja: kanarkowe wdrozenie puszczam komenda curl -H 'x-api-key: {key}' https://example.invalid/deploy")}}),
    ];
    let source_bytes = rows.iter().map(|r| format!("{r}\n")).collect::<String>();
    std::fs::write(&source, &source_bytes).unwrap();
    std::fs::write(
        root.join("catalog/sessions.jsonl"),
        format!(
            "{}\n",
            json!({"schema":"aicx.catalog.session.v1","agent":"codex","session_id":sid,"source_path":source,"project":"loctree/aicx","cwd":cwd,"date":"2026-10-01"})
        ),
    )
    .unwrap();

    let stats = aicx::source_index::build_with_reporter(
        &root,
        &[],
        false,
        false,
        false,
        Arc::new(NoopReporter),
    )
    .unwrap();
    assert_eq!(stats.lexical_docs, 1);

    let leaks = |text: &str| text.contains(&key) || text.contains(&hook);

    let chunks = aicx::vector_index::current_lexical_chunks().unwrap();
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].text.contains("kanarkowe wdrozenie"));
    assert!(chunks[0].text.contains("REDACTED"), "{}", chunks[0].text);
    assert!(!leaks(&chunks[0].text), "indexed text leaks a secret");
    assert!(
        !leaks(&chunks[0].metadata.to_string()),
        "index metadata leaks a secret"
    );

    let outcome =
        aicx::search_engine::try_semantic_search(&root, "kanarkowe wdrozenie", 5, &[], None, None)
            .unwrap();
    assert!(
        !outcome.results.is_empty(),
        "the session must stay findable"
    );
    for result in &outcome.results {
        assert!(
            !result.matched_lines.iter().any(|line| leaks(line)),
            "search preview leaks a secret"
        );
    }

    // Nothing the index wrote may hold the secret: extract cache, Tantivy
    // stored fields, parse ledger, manifests.
    let mut files = Vec::new();
    files_under(&root, &mut files);
    for path in files.iter().filter(|path| **path != source) {
        let bytes = std::fs::read(path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!leaks(&text), "{} holds a secret", path.display());
    }

    match previous {
        Some(value) => unsafe { std::env::set_var("AICX_HOME", value) },
        None => unsafe { std::env::remove_var("AICX_HOME") },
    }
    std::fs::remove_dir_all(root).unwrap();
}
