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

#[test]
fn config_source_root_falls_back_to_os_home_for_unmirrored_agy_and_x9bus_unless_isolated() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let test = std::env::temp_dir().join(format!(
        "aicx-source-root-fallback-{}-{nonce}",
        std::process::id()
    ));
    let home = test.join("home");
    let runtime = home.join(".aicx");
    let vault = test.join("vault");
    let archive = vault.join(".codex/archived_sessions");
    fs::create_dir_all(&archive).unwrap();
    fs::create_dir_all(&runtime).unwrap();
    let home = home.canonicalize().unwrap();
    let runtime = runtime.canonicalize().unwrap();
    let vault = vault.canonicalize().unwrap();
    let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));

    // Vault holds mirrored Codex rollouts, but NOT Antigravity SQLite or x9bus ledgers.
    let raw = [
        json!({"timestamp":"2026-12-01T00:00:00Z","type":"session_meta","payload":{"id":SESSION,"cwd":cwd,"timestamp":"2026-12-01T00:00:00Z"}}),
        json!({"timestamp":"2026-12-01T00:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":cwd}}),
        json!({"timestamp":"2026-12-01T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Vault codex session"}}),
    ]
    .map(|record| record.to_string())
    .join("\n")
        + "\n";
    fs::write(
        archive.join(format!("rollout-2026-12-01T00-00-00-{SESSION}.jsonl")),
        raw,
    )
    .unwrap();

    // OS HOME holds local Antigravity `.db` conversations and x9bus ledgers.
    let script = cwd.join("tests/fixtures/parser_engine/agy/build_db.py");
    assert!(
        Command::new("python3")
            .arg(script)
            .arg("emit")
            .arg("--home")
            .arg(&home)
            .arg("--cwd")
            .arg(
                aicx_parser::sanitize::strip_verbatim_prefix(cwd)
                    .display()
                    .to_string()
            )
            .status()
            .unwrap()
            .success()
    );
    let agy_id = "11111111-1111-4111-8111-111111111111";
    let bus_ledger = home.join(".x9bus/agent-bridge/buses/channel-7.jsonl");
    fs::create_dir_all(bus_ledger.parent().unwrap()).unwrap();
    fs::write(
        &bus_ledger,
        format!(
            "{}\n",
            json!({
                "schema": "codescribe.agent-user-message.v1",
                "kind": "agent_user_message",
                "source": "typed",
                "name": "adrian",
                "provider": "agy",
                "provider_session_id": agy_id,
                "text": "Decision: fallback bus ledger visible.",
                "emitted_at": "2026-12-08T10:00:00Z",
            })
        ),
    )
    .unwrap();

    fs::write(
        runtime.join("config.toml"),
        format!("[sources]\nroot = {}\n", json!(vault)),
    )
    .unwrap();

    // 1. `aicx sessions list --agent agy --all --json` discovers the OS-home `.db`.
    let listed = command(&home, &runtime)
        .args(["sessions", "list", "--agent", "agy", "--all", "--json"])
        .output()
        .unwrap();
    success(listed.clone());
    let rows: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|row| row["session_id"] == agy_id),
        "expected OS-home agy session via fallback, got {rows}"
    );

    // 2. `aicx extract agy --session <uuid> --conversation` extracts cleanly.
    let extracted_out = runtime.join("agy-fallback.md");
    success(
        command(&home, &runtime)
            .args([
                "extract",
                "agy",
                "--session",
                agy_id,
                "--conversation",
                "--output",
            ])
            .arg(&extracted_out)
            .output()
            .unwrap(),
    );
    assert!(fs::read_to_string(&extracted_out).unwrap().len() > 20);

    // 3. `aicx index` catalogs vault Codex + OS-home Agy + OS-home x9bus ledger,
    // and a second `aicx index` stays on `refresh_hot` without failing containment.
    success(command(&home, &runtime).arg("index").output().unwrap());
    let catalog_lines = fs::read_to_string(runtime.join("catalog/sessions.jsonl")).unwrap();
    assert!(catalog_lines.contains(SESSION), "{catalog_lines}");
    assert!(catalog_lines.contains(agy_id), "{catalog_lines}");
    assert!(
        catalog_lines.contains("bus-x9bus-channel-7-agy"),
        "{catalog_lines}"
    );
    success(command(&home, &runtime).arg("index").output().unwrap());

    // 4. Explicit `[sources].isolate = true` disables OS-home fallback.
    fs::write(
        runtime.join("config.toml"),
        format!("[sources]\nroot = {}\nisolate = true\n", json!(vault)),
    )
    .unwrap();
    let isolated_list = command(&home, &runtime)
        .args(["sessions", "list", "--agent", "agy", "--all", "--json"])
        .output()
        .unwrap();
    success(isolated_list.clone());
    let isolated_rows: serde_json::Value = serde_json::from_slice(&isolated_list.stdout).unwrap();
    assert_eq!(isolated_rows.as_array().unwrap().len(), 0);

    // 5. An existing but not-yet-synced empty vault still falls back to OS home when `!isolate`.
    let empty_vault = test.join("empty-vault");
    fs::create_dir_all(&empty_vault).unwrap();
    let empty_vault = empty_vault.canonicalize().unwrap();
    fs::write(
        runtime.join("config.toml"),
        format!("[sources]\nroot = {}\n", json!(empty_vault)),
    )
    .unwrap();
    let empty_vault_list = command(&home, &runtime)
        .args(["sessions", "list", "--agent", "agy", "--all", "--json"])
        .output()
        .unwrap();
    success(empty_vault_list.clone());
    let empty_vault_rows: serde_json::Value =
        serde_json::from_slice(&empty_vault_list.stdout).unwrap();
    assert!(
        empty_vault_rows
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["session_id"] == agy_id),
        "expected empty vault to admit OS-home fallback, got {empty_vault_rows}"
    );

    // 6. Empty config vault + sessions only under external `COPILOT_HOME` starts,
    // lists, and indexes cleanly; same-home `[sources].root` + external `COPILOT_HOME`
    // is admitted by `SourceAllowlist` as well.
    let copilot_only_test = test.join("copilot-only");
    let copilot_os_home = copilot_only_test.join("os-home");
    let copilot_runtime = copilot_os_home.join(".aicx");
    let copilot_empty_vault = copilot_only_test.join("vault");
    let custom_copilot_home = copilot_only_test.join("custom-copilot-home");
    let copilot_sid = "22222222-2222-4222-8222-222222222222";
    let copilot_session_dir = custom_copilot_home.join("session-state").join(copilot_sid);
    fs::create_dir_all(&copilot_os_home).unwrap();
    fs::create_dir_all(&copilot_runtime).unwrap();
    fs::create_dir_all(&copilot_empty_vault).unwrap();
    fs::create_dir_all(&copilot_session_dir).unwrap();
    let copilot_os_home = copilot_os_home.canonicalize().unwrap();
    let copilot_runtime = copilot_runtime.canonicalize().unwrap();
    let copilot_empty_vault = copilot_empty_vault.canonicalize().unwrap();
    let custom_copilot_home = custom_copilot_home.canonicalize().unwrap();
    fs::write(
        copilot_session_dir.join("events.jsonl"),
        format!(
            "{}\n{}\n",
            json!({
                "type": "session.start",
                "timestamp": "2026-12-08T10:00:00Z",
                "data": { "sessionId": copilot_sid, "context": { "cwd": cwd } }
            }),
            json!({
                "type": "user.message",
                "timestamp": "2026-12-08T10:00:05Z",
                "data": { "content": "Custom COPILOT_HOME fallback session" }
            })
        ),
    )
    .unwrap();
    fs::write(
        copilot_runtime.join("config.toml"),
        format!("[sources]\nroot = {}\n", json!(copilot_empty_vault)),
    )
    .unwrap();
    let copilot_listed = command(&copilot_os_home, &copilot_runtime)
        .env("COPILOT_HOME", &custom_copilot_home)
        .args(["sessions", "list", "--agent", "copilot", "--all", "--json"])
        .output()
        .unwrap();
    success(copilot_listed.clone());
    let copilot_rows: serde_json::Value = serde_json::from_slice(&copilot_listed.stdout).unwrap();
    assert!(
        copilot_rows
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["session_id"] == copilot_sid),
        "expected empty vault + COPILOT_HOME fallback, got {copilot_rows}"
    );

    // Same-home `[sources].root` + external `COPILOT_HOME` indexes without allowlist rejection.
    fs::write(
        copilot_runtime.join("config.toml"),
        format!("[sources]\nroot = {}\n", json!(copilot_os_home)),
    )
    .unwrap();
    success(
        command(&copilot_os_home, &copilot_runtime)
            .env("COPILOT_HOME", &custom_copilot_home)
            .arg("index")
            .output()
            .unwrap(),
    );
    let same_home_catalog =
        fs::read_to_string(copilot_runtime.join("catalog/sessions.jsonl")).unwrap();
    assert!(
        same_home_catalog.contains(copilot_sid),
        "expected same-home config + COPILOT_HOME session in catalog: {same_home_catalog}"
    );

    fs::remove_dir_all(test).unwrap();
}
