#![cfg(feature = "app")]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::json;

const SESSION: &str = "00000000-0000-4000-8000-000000000011";

fn command(home: &Path, runtime: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aicx"));
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AICX_HOME", runtime)
        .env_remove("AICX_SOURCE_ROOT")
        .env_remove("AICX_ALLOW_TMP")
        .env("AICX_NO_MUTATION_WARN", "1");
    command
}

fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn index_selects_raw_vault_and_extract_uses_persistent_root() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let test = std::env::temp_dir().join(format!(
        "aicx-source-root-test-{}-{nonce}",
        std::process::id()
    ));
    let home = test.join("home");
    let runtime = home.join(".aicx");
    let vault = test.join("vault");
    let archive = vault.join(".codex/archived_sessions");
    fs::create_dir_all(&archive).unwrap();
    fs::create_dir_all(&runtime).unwrap();
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
    let raw = [
        json!({"timestamp":"2026-11-01T00:00:00Z","type":"session_meta","payload":{"id":SESSION,"cwd":cwd,"timestamp":"2026-11-01T00:00:00Z"}}),
        json!({"timestamp":"2026-11-01T00:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":cwd}}),
        json!({"timestamp":"2026-11-01T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Frontier archive canary session"}}),
    ].map(|record| record.to_string()).join("\n") + "\n";
    let transcript = archive.join(format!("rollout-2026-11-01T00-00-00-{SESSION}.jsonl"));
    fs::write(&transcript, raw).unwrap();

    success(
        command(&home, &runtime)
            .args(["index", "--source-root"])
            .arg(&vault)
            .output()
            .unwrap(),
    );
    let catalog = fs::read_to_string(runtime.join("catalog/sessions.jsonl")).unwrap();
    let admitted: serde_json::Value = serde_json::from_str(catalog.trim()).unwrap();
    assert_eq!(
        admitted["source_path"],
        transcript.canonicalize().unwrap().to_str().unwrap()
    );
    assert!(runtime.join("indexed/_all/hybrid/CURRENT").exists());

    fs::write(
        runtime.join("config.toml"),
        format!("[sources]\nroot = {}\n", json!(vault)),
    )
    .unwrap();
    let output = runtime.join("canary.md");
    success(
        command(&home, &runtime)
            .args([
                "extract",
                "codex",
                "--session",
                SESSION,
                "--conversation",
                "--output",
            ])
            .arg(&output)
            .output()
            .unwrap(),
    );
    assert!(
        fs::read_to_string(output)
            .unwrap()
            .contains("Frontier archive canary session")
    );

    let bad = command(&home, &runtime)
        .args(["--source-root", "missing-relative", "index"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("source root must be absolute"));
    assert_eq!(
        fs::read_to_string(runtime.join("catalog/sessions.jsonl")).unwrap(),
        catalog
    );
    fs::remove_dir_all(test).unwrap();
}
