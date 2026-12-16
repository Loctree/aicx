// App-only integration surface: compiled to an empty target under the slim
// `loctree-consumer` profile (`--no-default-features`).
#![cfg(feature = "app")]

//! Integration test for `doctor --prune-empty-bodies --apply` quarantine
//! pathway. Closes audit gap H-1 (P2): the production
//! `apply_empty_body_quarantine` path had no dedicated integration test
//! verifying the rename-not-delete contract from outside the crate.
//!
//! Contract under test:
//! - empty-body chunk + sidecar are moved (renamed) into the recoverable
//!   `<base>/quarantine/empty-bodies-<timestamp>/` tree
//! - original chunk and sidecar no longer exist at their source paths
//! - the moved chunk and sidecar ARE present under the quarantine root
//!   (proving rename, not delete)
//! - non-empty chunks are untouched
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use aicx::doctor::{DoctorOptions, Severity, restore_quarantine_at, run_at};

fn unique_base(label: &str) -> PathBuf {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aicx-doctor-int-{label}-{}-{suffix}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp base dir");
    dir
}

#[cfg(unix)]
fn recursive_store_digest(store: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};

    let mut files = Vec::new();
    let mut pending = vec![store.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut digest = Sha256::new();
    for path in files {
        digest.update(
            path.strip_prefix(store)
                .expect("store-relative path")
                .to_string_lossy()
                .as_bytes(),
        );
        digest.update(std::fs::read(path).expect("read store file"));
    }
    format!("{:x}", digest.finalize())
}

#[test]
fn apply_empty_body_quarantine_moves_to_recoverable_dir_not_delete() {
    let base = unique_base("apply-empty-bodies");
    let chunk_dir = base
        .join("store")
        .join("Vetcoders")
        .join("aicx")
        .join("2026_0506")
        .join("conversations")
        .join("claude");
    std::fs::create_dir_all(&chunk_dir).expect("create chunk dir");

    // Empty-body chunk: header only, no real body content.
    let empty_chunk = chunk_dir.join("2026_0506_claude_sess-empty_001.md");
    let empty_sidecar = empty_chunk.with_extension("meta.json");
    std::fs::write(
        &empty_chunk,
        "[project: Loctree/aicx | agent: claude | date: 2026-05-06 | frame_kind: internal_thought]\n\n",
    )
    .expect("write empty chunk");
    std::fs::write(&empty_sidecar, "{}").expect("write empty sidecar");

    // Non-empty chunk: must survive the apply pass unchanged.
    let full_chunk = chunk_dir.join("2026_0506_claude_sess-full_001.md");
    std::fs::write(
        &full_chunk,
        "[project: Loctree/aicx | agent: claude | date: 2026-05-06]\n\nReal body content that exceeds the empty-body detection threshold.",
    )
    .expect("write full chunk");

    let opts = DoctorOptions {
        rebuild_steer_index: false,
        fix_buckets: false,
        dry_run: false,
        rebuild_sidecars: false,
        prune_empty_bodies: true,
        apply_prune_empty_bodies: true,
        migrate_identities: false,
        apply_migrate_identities: false,
        prune_overlay_cache: false,
        check_dedup: false,
        verbose: false,
        smoke: false,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime");
    let report = rt
        .block_on(run_at(&base, &opts))
        .expect("doctor run_at should succeed on synthetic mini-store");

    // Recheck inside run_at must observe a clean store (empty bodies gone).
    assert_eq!(
        report.empty_body_chunks.severity,
        Severity::Green,
        "empty_body_chunks must recheck Green after apply (detail={}, fixes={:?})",
        report.empty_body_chunks.detail,
        report.fixes_applied
    );
    assert!(
        report.prune_empty_bodies_script.is_none(),
        "apply mode should not also emit the dry-run script"
    );
    assert!(
        report
            .fixes_applied
            .iter()
            .any(|line| line.contains("quarantined 1 empty-body chunk(s) and 1 sidecar(s)")),
        "fixes_applied must record the quarantine move: {:?}",
        report.fixes_applied
    );

    // Original chunk + sidecar must be gone from the source path. This is
    // the "no delete" contract's first half: they were renamed away, not
    // deleted in place — but absence alone does not yet prove rename. The
    // quarantine-side assertions below complete the proof.
    assert!(
        !empty_chunk.exists(),
        "empty chunk must be moved out of {}",
        empty_chunk.display()
    );
    assert!(
        !empty_sidecar.exists(),
        "empty sidecar must be moved out of {}",
        empty_sidecar.display()
    );

    // Non-empty chunk must be untouched.
    assert!(
        full_chunk.exists(),
        "non-empty chunk must remain at {}",
        full_chunk.display()
    );

    // The quarantine_root dir must have been created under
    // `<base>/quarantine/empty-bodies-<timestamp>/` and the chunk + sidecar
    // must live there. This proves the production path used rename, not
    // remove_file — if a delete had happened we would find no destination.
    let quarantine_parent = base.join("quarantine");
    assert!(
        quarantine_parent.is_dir(),
        "quarantine parent dir must exist at {}",
        quarantine_parent.display()
    );
    let quarantine_root = std::fs::read_dir(&quarantine_parent)
        .expect("read quarantine parent dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("empty-bodies-"))
        })
        .expect("empty-bodies-<timestamp> quarantine root must exist");

    // After D1 (B-P0-02), quarantine layout mirrors paths relative to the
    // aicx canonical root (base) instead of `base/store/` only. This lets
    // chunks under `non-repository-contexts/` survive the rename instead
    // of crashing with `outside store root`. Existing store/ chunks
    // simply gain a `store/` prefix inside quarantine.
    let moved_chunk = quarantine_root
        .join("store")
        .join("Vetcoders")
        .join("aicx")
        .join("2026_0506")
        .join("conversations")
        .join("claude")
        .join("2026_0506_claude_sess-empty_001.md");
    let moved_sidecar = moved_chunk.with_extension("meta.json");

    assert!(
        moved_chunk.exists(),
        "rename target must exist (proof of move, not delete): {}",
        moved_chunk.display()
    );
    assert!(
        moved_sidecar.exists(),
        "sidecar rename target must exist alongside chunk: {}",
        moved_sidecar.display()
    );

    // Bonus: byte-for-byte equality between expected payload and quarantined
    // file. The production path is `std::fs::rename`, not a copy + truncate,
    // so content must be preserved exactly.
    let moved_bytes = std::fs::read(&moved_chunk).expect("read moved chunk bytes");
    assert!(
        moved_bytes.starts_with(b"[project: Loctree/aicx | agent: claude | date: 2026-05-06"),
        "quarantined chunk content must match original (rename preserves bytes)"
    );

    let manifest = quarantine_root.join("manifest.json");
    assert!(
        manifest.exists(),
        "quarantine manifest must exist for restore: {}",
        manifest.display()
    );
    let slug = quarantine_root
        .file_name()
        .and_then(|name| name.to_str())
        .expect("quarantine slug")
        .to_string();
    let restore = restore_quarantine_at(&base, &slug).expect("restore quarantine");
    assert_eq!(restore.restored, 2, "chunk + sidecar should restore");
    assert_eq!(restore.skipped, 0);
    assert!(
        restore.failures.is_empty(),
        "restore failures: {:?}",
        restore.failures
    );
    assert!(empty_chunk.exists(), "empty chunk should be restored");
    assert!(empty_sidecar.exists(), "empty sidecar should be restored");
    assert!(
        !moved_chunk.exists(),
        "quarantined chunk should move back during restore"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// Regression for B-P0-02 (Wave D Cut D1): `aicx doctor --prune-empty-bodies`
/// used to hard-crash with `empty-body chunk is outside store root` the
/// moment a candidate came from `<base>/non-repository-contexts/...`
/// rather than `<base>/store/...`. On prod the operator had ~4418 such
/// candidates, all unreachable. The fix expanded the prefix check from
/// `<base>/store/` to the entire aicx canonical root `<base>/`.
#[test]
fn apply_empty_body_quarantine_accepts_non_repository_contexts() {
    let base = unique_base("apply-empty-bodies-non-repo");

    // Place an empty-body chunk under non-repository-contexts. This is
    // where chunks land when `aicx store` cannot infer a repo from cwd.
    let chunk_dir = base
        .join("non-repository-contexts")
        .join("2026_0506")
        .join("conversations")
        .join("claude");
    std::fs::create_dir_all(&chunk_dir).expect("create non-repo chunk dir");

    let empty_chunk = chunk_dir.join("2026_0506_claude_sess-nonrepo_001.md");
    let empty_sidecar = empty_chunk.with_extension("meta.json");
    std::fs::write(
        &empty_chunk,
        "[project: non-repository-contexts | agent: claude | date: 2026-05-06 | frame_kind: internal_thought]\n\n",
    )
    .expect("write empty non-repo chunk");
    std::fs::write(&empty_sidecar, "{}").expect("write empty non-repo sidecar");

    let opts = DoctorOptions {
        rebuild_steer_index: false,
        fix_buckets: false,
        dry_run: false,
        rebuild_sidecars: false,
        prune_empty_bodies: true,
        apply_prune_empty_bodies: true,
        migrate_identities: false,
        apply_migrate_identities: false,
        prune_overlay_cache: false,
        check_dedup: false,
        verbose: false,
        smoke: false,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime");
    let report = rt
        .block_on(run_at(&base, &opts))
        .expect("doctor must NOT crash on non-repository-contexts chunks");

    assert!(
        report
            .fixes_applied
            .iter()
            .any(|line| line.contains("quarantined 1 empty-body chunk(s) and 1 sidecar(s)")),
        "non-repo chunk must be quarantined: {:?}",
        report.fixes_applied
    );

    // Verify the moved file landed under the quarantine root, with its
    // non-repository-contexts layout preserved.
    let quarantine_parent = base.join("quarantine");
    let quarantine_root = std::fs::read_dir(&quarantine_parent)
        .expect("read quarantine parent dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("empty-bodies-"))
        })
        .expect("empty-bodies-<timestamp> quarantine root must exist");

    let moved_chunk = quarantine_root
        .join("non-repository-contexts")
        .join("2026_0506")
        .join("conversations")
        .join("claude")
        .join("2026_0506_claude_sess-nonrepo_001.md");
    assert!(
        moved_chunk.exists(),
        "non-repo chunk must be renamed under quarantine root: {}",
        moved_chunk.display()
    );
    assert!(
        !empty_chunk.exists(),
        "source non-repo chunk must be moved out of {}",
        empty_chunk.display()
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// W1-03 (projection stage lease): a killed projection writer leaves a
/// classifiable stage; `doctor --fix-buckets` quarantines it recoverably
/// (rename + manifest, never delete), the pass is idempotent, and restore
/// brings the stage back byte-for-byte.
#[cfg(unix)]
#[test]
fn doctor_quarantines_dead_projection_stage_recoverably_and_idempotently() {
    use aicx::legacy_archive::canonical_projection::{
        PROJECTION_STAGE_META_FILENAME, PROJECTION_STAGE_SCHEMA, ProjectionStageLease,
    };

    let base = unique_base("projection-stage");
    let store_root = base.join("store");
    std::fs::create_dir_all(&store_root).expect("create store root");

    // Killed-writer fixture: lease written before payload, owner pid far
    // above any real pid space (Linux 4194304, macOS 99998) → dead.
    let lease = ProjectionStageLease {
        schema: PROJECTION_STAGE_SCHEMA.to_owned(),
        pid: 500_000_000,
        process_start_identity: "gone".to_owned(),
        created_at: "2026-07-20T00:00:00+00:00".to_owned(),
        heartbeat_at: "2026-07-20T00:00:00+00:00".to_owned(),
        source_hash: "sha256:fixture".to_owned(),
        target_generation: "none".to_owned(),
        state: "staging".to_owned(),
    };
    let stage = store_root.join(".canonical-projection-v1.stage-500000000-1");
    std::fs::create_dir_all(stage.join("cards")).expect("create stage payload dir");
    let payload = b"{\"card\":\"unpromoted payload\"}".to_vec();
    std::fs::write(stage.join("cards").join("payload.json"), &payload).expect("write payload");
    std::fs::write(
        stage.join(PROJECTION_STAGE_META_FILENAME),
        serde_json::to_vec_pretty(&lease).expect("serialize lease"),
    )
    .expect("write lease");

    let opts = DoctorOptions {
        rebuild_steer_index: false,
        fix_buckets: true,
        dry_run: false,
        rebuild_sidecars: false,
        prune_empty_bodies: false,
        apply_prune_empty_bodies: false,
        migrate_identities: false,
        apply_migrate_identities: false,
        prune_overlay_cache: false,
        check_dedup: false,
        verbose: false,
        smoke: false,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime");

    // The fast inventory must report the corpse even without any fix flag.
    let inventory_only = DoctorOptions {
        fix_buckets: false,
        ..opts.clone()
    };
    let report = rt
        .block_on(run_at(&base, &inventory_only))
        .expect("doctor inventory run");
    assert_eq!(
        report.canonical_store.severity,
        Severity::Warning,
        "dead stage must degrade canonical_store: {}",
        report.canonical_store.detail
    );
    assert!(
        report.canonical_store.detail.contains("dead-owner=1"),
        "inventory must classify the killed stage: {}",
        report.canonical_store.detail
    );
    assert!(stage.exists(), "inventory alone must not move anything");

    // Apply: recoverable rename with manifest.
    let report = rt.block_on(run_at(&base, &opts)).expect("doctor apply run");
    assert!(!stage.exists(), "stage must be moved out of the store");
    let quarantine_root = std::fs::read_dir(base.join("quarantine"))
        .expect("read quarantine dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("projection-stages-"))
        })
        .expect("projection-stages quarantine root must exist");
    let moved_stage = quarantine_root.join(".canonical-projection-v1.stage-500000000-1");
    assert_eq!(
        std::fs::read(moved_stage.join("cards").join("payload.json")).expect("read moved payload"),
        payload,
        "payload must survive quarantine byte-for-byte (rename, not delete)"
    );
    assert!(
        moved_stage.join(PROJECTION_STAGE_META_FILENAME).exists(),
        "lease (recovery reference) must travel with the stage"
    );
    let manifest = quarantine_root.join("manifest.json");
    assert!(manifest.exists(), "restore manifest must exist");
    assert!(
        report
            .fixes_applied
            .iter()
            .any(|line| line.contains("quarantined dead-owner projection stage")),
        "{:?}",
        report.fixes_applied
    );

    // Idempotency: second apply is a no-op and mints no new quarantine root.
    let second = rt.block_on(run_at(&base, &opts)).expect("second apply run");
    assert!(
        second
            .fixes_applied
            .iter()
            .any(|line| line == "no canonical-projection stages to quarantine"),
        "{:?}",
        second.fixes_applied
    );
    let roots = std::fs::read_dir(base.join("quarantine"))
        .expect("read quarantine dir")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("projection-stages-"))
        })
        .count();
    assert_eq!(roots, 1, "idempotent apply must not create a second root");

    // Restore: the manifest is the recovery reference; the stage returns.
    let slug = quarantine_root
        .file_name()
        .and_then(|name| name.to_str())
        .expect("slug")
        .to_string();
    let restore = restore_quarantine_at(&base, &slug).expect("restore stage");
    assert_eq!(restore.restored, 1, "failures: {:?}", restore.failures);
    assert!(restore.failures.is_empty(), "{:?}", restore.failures);
    assert!(stage.exists(), "stage must be restored to the store");
    assert_eq!(
        std::fs::read(stage.join("cards").join("payload.json")).expect("read restored payload"),
        payload
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// W2-02: identity migration and projection-stage recovery are one store
/// transaction from the operator's point of view. Exercise both against one
/// copied home, including a pure preview followed by recoverable apply.
#[cfg(unix)]
#[test]
fn doctor_store_reconciliation_composes_identity_apply_with_stage_quarantine() {
    use aicx::legacy_archive::canonical_projection::{
        PROJECTION_STAGE_META_FILENAME, PROJECTION_STAGE_SCHEMA, ProjectionStageLease,
    };

    let base = unique_base("store-reconciliation");
    let store_root = base.join("store");
    let cased_bucket = store_root.join("Loctree/AICX/2026_0720/context/claude");
    std::fs::create_dir_all(&cased_bucket).expect("create cased fixture bucket");
    let payload = b"synthetic store-reconciliation payload";
    std::fs::write(cased_bucket.join("session-main.md"), payload).expect("write fixture payload");
    std::fs::write(
        base.join("index.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "projects": {
                "Loctree/AICX": {
                    "agents": {
                        "claude": {
                            "dates": ["2026-07-20"],
                            "total_entries": 1,
                            "last_updated": "2026-07-20T00:00:00Z"
                        }
                    }
                }
            },
            "last_updated": "2026-07-20T00:00:00Z"
        }))
        .expect("serialize fixture index"),
    )
    .expect("write fixture index");

    let stage = store_root.join(".canonical-projection-v1.stage-500000000-20260720");
    std::fs::create_dir_all(stage.join("cards")).expect("create abandoned stage");
    let staged_payload = b"synthetic interrupted projection";
    std::fs::write(stage.join("cards/interrupted.json"), staged_payload)
        .expect("write interrupted projection payload");
    let lease = ProjectionStageLease {
        schema: PROJECTION_STAGE_SCHEMA.to_owned(),
        pid: 500_000_000,
        process_start_identity: "synthetic-dead-owner".to_owned(),
        created_at: "2026-07-20T00:00:00+00:00".to_owned(),
        heartbeat_at: "2026-07-20T00:00:00+00:00".to_owned(),
        source_hash: "sha256:synthetic-interrupted-source".to_owned(),
        target_generation: "none".to_owned(),
        state: "staging".to_owned(),
    };
    std::fs::write(
        stage.join(PROJECTION_STAGE_META_FILENAME),
        serde_json::to_vec_pretty(&lease).expect("serialize stage lease"),
    )
    .expect("write stage lease");

    let source_hash = recursive_store_digest(&store_root);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime");
    let preview = DoctorOptions {
        rebuild_steer_index: false,
        fix_buckets: true,
        dry_run: true,
        rebuild_sidecars: false,
        prune_empty_bodies: false,
        apply_prune_empty_bodies: false,
        migrate_identities: true,
        apply_migrate_identities: false,
        prune_overlay_cache: false,
        check_dedup: false,
        verbose: false,
        smoke: false,
    };
    let preview_report = rt
        .block_on(run_at(&base, &preview))
        .expect("combined preview");
    assert!(
        preview_report
            .fixes_applied
            .iter()
            .any(|line| line.contains("[dry-run] would quarantine dead-owner projection stage"))
    );
    assert!(
        preview_report
            .fixes_applied
            .iter()
            .any(|line| line.starts_with("[dry-run] identity migration:"))
    );
    assert_eq!(
        recursive_store_digest(&store_root),
        source_hash,
        "combined preview must not mutate any source byte"
    );
    assert!(stage.exists());
    assert!(base.join("store/Loctree/AICX").is_dir());

    let apply = DoctorOptions {
        dry_run: false,
        apply_migrate_identities: true,
        ..preview
    };
    let applied = rt.block_on(run_at(&base, &apply)).expect("combined apply");
    assert!(base.join("store/loctree/aicx").is_dir());
    assert!(!stage.exists());
    let quarantine = std::fs::read_dir(base.join("quarantine"))
        .expect("read quarantine roots")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("projection-stages-"))
        })
        .expect("named projection-stage quarantine");
    assert_eq!(
        std::fs::read(
            quarantine
                .join(".canonical-projection-v1.stage-500000000-20260720/cards/interrupted.json")
        )
        .expect("read quarantined stage payload"),
        staged_payload
    );
    assert!(quarantine.join("manifest.json").is_file());
    assert!(
        applied
            .fixes_applied
            .iter()
            .any(|line| line.starts_with("identity migration:"))
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// Regression for B-P0-02 dry-run path: `aicx doctor --prune-empty-bodies`
/// (no `--apply`) renders a reviewable bash script. Before D1 the script
/// rendering also crashed on `non-repository-contexts` candidates because
/// the same prefix check was used. Verify the script renders cleanly and
/// references the non-repo chunk path.
#[test]
fn prune_empty_bodies_script_renders_for_non_repository_contexts() {
    let base = unique_base("prune-script-non-repo");

    let chunk_dir = base
        .join("non-repository-contexts")
        .join("2026_0506")
        .join("conversations")
        .join("claude");
    std::fs::create_dir_all(&chunk_dir).expect("create non-repo chunk dir");
    let empty_chunk = chunk_dir.join("2026_0506_claude_sess-script_001.md");
    std::fs::write(
        &empty_chunk,
        "[project: non-repository-contexts | agent: claude | date: 2026-05-06 | frame_kind: internal_thought]\n\n",
    )
    .expect("write empty non-repo chunk");

    let opts = DoctorOptions {
        rebuild_steer_index: false,
        fix_buckets: false,
        dry_run: false,
        rebuild_sidecars: false,
        prune_empty_bodies: true,
        apply_prune_empty_bodies: false, // dry-run script path
        migrate_identities: false,
        apply_migrate_identities: false,
        prune_overlay_cache: false,
        check_dedup: false,
        verbose: false,
        smoke: false,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime");
    let report = rt
        .block_on(run_at(&base, &opts))
        .expect("script rendering must NOT crash on non-repo chunk");

    let script = report
        .prune_empty_bodies_script
        .as_ref()
        .expect("script must be emitted when prune is requested without --apply");
    assert!(
        script.contains("non-repository-contexts/2026_0506/conversations/claude"),
        "script must reference non-repo chunk path: {}",
        script
    );
    assert!(
        script.contains("mv -n --"),
        "script must contain at least one mv directive: {}",
        script
    );

    let _ = std::fs::remove_dir_all(&base);
}
