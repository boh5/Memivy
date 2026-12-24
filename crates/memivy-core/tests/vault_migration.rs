//! End-to-end lossless migration test from a real Memivy v0.1.14 (Schema 3) SQLite
//! `MemoryStore` (`memivy.db`) to the clean-sheet LLM Wiki `VaultStore`.
use memivy_core::{
    memory::{
        CaptureRequest, EditRequest, ImportFile, ImportRequest, MemoryStore, Origin,
        RecordKey as LegacyRecordKey, WorkspaceDraft,
    },
    model_cache,
    vault::{
        RawListQuery, RawOrigin, RecordKind, VaultStore, WikiListQuery, detect_legacy_db,
        migrate_legacy_db,
    },
};
use std::fs;
use uuid::Uuid;

#[test]
fn lossless_v0114_schema3_sqlite_migration_preserves_all_data_and_cleans_only_embedding_cache() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let model_cache_root = dir.path().join("caches/com.memivy.app/models");
    let target_vault = dir.path().join("Memivy");

    // 1. Seed a real legacy v0.1.14 Schema 3 SQLite library (`memivy.db`).
    let legacy = MemoryStore::open_application(&app_dir).unwrap();

    // Collections
    let col_work = Uuid::new_v4().to_string();
    let col_arch = Uuid::new_v4().to_string();
    legacy
        .save_collection(&col_work, "工作项目", "Work notes & decisions", None)
        .unwrap();
    legacy
        .save_collection(&col_arch, "Architecture", "System architecture", None)
        .unwrap();

    // Active user capture + multi-version edited memory + pinned + 2 collections
    let cap1 = legacy
        .capture(&CaptureRequest {
            request_id: Uuid::new_v4().to_string(),
            text: "Decided to move Memivy to a clean-sheet Markdown folder.".into(),
            origin: Origin::User {
                app: "Memivy".into(),
                project: Some("memivy".into()),
                uri: None,
            },
        })
        .unwrap();
    let edit1 = legacy
        .edit_memory(&EditRequest {
            request_id: Uuid::new_v4().to_string(),
            memory_id: cap1.memory_id.clone(),
            expected_version: cap1.version_id.clone(),
            title: "Memivy 架构决策".into(),
            body: "确定采用本地 Markdown Vault + FTS5 缓存，放弃向量 RAG。".into(),
        })
        .unwrap();
    let _edit2 = legacy
        .edit_memory(&EditRequest {
            request_id: Uuid::new_v4().to_string(),
            memory_id: cap1.memory_id.clone(),
            expected_version: edit1.after_version.unwrap(),
            title: "Memivy 架构决策".into(),
            body: "确定采用本地 Markdown Vault + FTS5 缓存 + CAS 撤销，放弃向量 RAG。".into(),
        })
        .unwrap();
    let legacy_key = LegacyRecordKey {
        kind: "memory".into(),
        id: cap1.memory_id.clone(),
    };
    legacy.pin_record(&legacy_key, true).unwrap();
    legacy.collect_record(&col_work, &legacy_key, true).unwrap();
    legacy.collect_record(&col_arch, &legacy_key, true).unwrap();

    // MCP / Agent capture
    let _mcp_cap = legacy
        .mcp_capture(
            &CaptureRequest {
                request_id: Uuid::new_v4().to_string(),
                text: "I prefer dark mode OFF and Miro white/yellow styling.".into(),
                origin: Origin::Agent {
                    app: "Claude Code".into(),
                    project: Some("memivy".into()),
                    uri: None,
                },
            },
            "UI Preference",
            "User prefers Miro white/yellow styling.",
        )
        .unwrap();

    // Imported file (Schema 3 `import_batches` + `Origin::Imported`)
    let _imp = legacy
        .import_files(&ImportRequest {
            request_id: Uuid::new_v4().to_string(),
            files: vec![ImportFile {
                file_name: "external-research.md".into(),
                text: "Benchmark notes from external blog: SQLite FTS5 trigram.".into(),
            }],
        })
        .unwrap();

    // Trashed memory (should migrate to `.trash/`, NOT active `wiki/`).
    let trashed = legacy
        .capture(&CaptureRequest {
            request_id: Uuid::new_v4().to_string(),
            text: "Temporary draft note moved to trash.".into(),
            origin: Origin::User {
                app: "Memivy".into(),
                project: None,
                uri: None,
            },
        })
        .unwrap();
    legacy
        .trash_memory(&trashed.memory_id, &trashed.version_id)
        .unwrap();

    // Conversation + workspace draft
    let conv_id = Uuid::new_v4().to_string();
    legacy
        .create_scoped_conversation(&conv_id, "Architecture discussion", Some(&col_arch))
        .unwrap();
    legacy
        .save_workspace_draft(&WorkspaceDraft {
            destination: None,
            key: "input".into(),
            request_id: Uuid::new_v4().to_string(),
            title: String::new(),
            body: "Unsaved quick thought".into(),
            expected_version: None,
            origin: None,
            context: vec![],
            context_export: None,
        })
        .unwrap();

    // Synthetic obsolete Qwen3-Embedding cache + preserved Qwen3-ASR speech cache.
    let emb_dir = model_cache_root.join(model_cache::OBSOLETE_EMBEDDING_REPO_DIR);
    let asr_dir = model_cache_root.join("models--ggml-org--Qwen3-ASR-0.6B-GGUF");
    fs::create_dir_all(&emb_dir).unwrap();
    fs::create_dir_all(&asr_dir).unwrap();
    fs::write(emb_dir.join("embedding.gguf"), vec![0u8; 4096]).unwrap();
    fs::write(asr_dir.join("speech.gguf"), vec![1u8; 2048]).unwrap();

    drop(legacy);

    // 2. Detect legacy DB before migration.
    let detected = detect_legacy_db(&app_dir, Some(&model_cache_root));
    assert_eq!(detected.status, "ready_to_migrate");
    assert_eq!(detected.counts.as_ref().unwrap().memories, 3);
    assert_eq!(detected.obsolete_embedding_cache_bytes, 4096);

    // 3. Execute zero-LLM lossless migration.
    let result = migrate_legacy_db(&app_dir, &target_vault, true, Some(&model_cache_root)).unwrap();
    assert_eq!(result.migrated_wiki, 3);
    assert_eq!(result.migrated_raw, 3);
    assert!(result.migrated_versions >= 5); // cap1 has 3 versions + 2 other active memories
    assert_eq!(result.migrated_trash, 2); // 1 trashed memory + 1 trashed capture
    assert_eq!(result.migrated_conversations, 1);
    assert!(result.backup_path.is_file()); // Original memivy.db archived intact in legacy/!
    assert!(!app_dir.join("memivy.db").exists());
    assert_eq!(result.freed_embedding_cache_bytes, 4096);
    assert!(!emb_dir.exists());
    assert!(asr_dir.join("speech.gguf").is_file()); // Speech model 100% preserved!

    // Post-migration detection reports `"migrated"`.
    let after_detect = detect_legacy_db(&app_dir, Some(&model_cache_root));
    assert_eq!(after_detect.status, "migrated");

    // 4. Open migrated Vault via `VaultStore` and verify every single artifact!
    let store = VaultStore::open(&app_dir, None, false).unwrap();
    let wiki_page = store.list_wiki(&WikiListQuery::default()).unwrap();
    assert_eq!(wiki_page.items.len(), 3);

    // Verify pinned + multi-collection + full version history on "Memivy 架构决策".
    let arch_item = wiki_page
        .items
        .iter()
        .find(|w| w.title == "Memivy 架构决策")
        .expect("migrated architecture memory");
    assert!(arch_item.pinned);
    assert_eq!(arch_item.collections.len(), 2);
    let arch_detail = store.read_wiki(&arch_item.record_key.rel_path).unwrap();
    assert!(arch_detail.body.contains("CAS 撤销"));
    assert_eq!(arch_detail.sources.len(), 1);
    assert!(arch_detail.sources[0].available);

    let history = store
        .page_history(&arch_item.record_key.rel_path, 20)
        .unwrap();
    assert_eq!(history.len(), 3);

    // Verify imported memory retained `has_imported == true`.
    let imp_item = wiki_page
        .items
        .iter()
        .find(|w| w.has_imported)
        .expect("migrated imported memory");
    assert!(imp_item.has_imported);

    // Verify raw notes preserve origins (User, Mcp, Imported).
    let raw_page = store.list_raw(&RawListQuery::default()).unwrap();
    assert_eq!(raw_page.items.len(), 3);
    assert!(raw_page.items.iter().any(|r| r.origin == RawOrigin::Mcp));
    assert!(
        raw_page
            .items
            .iter()
            .any(|r| r.origin == RawOrigin::Imported)
    );
    assert!(raw_page.items.iter().any(|r| r.origin == RawOrigin::User));

    // Verify trashed items exist in `.trash/`.
    let trash = store.list_trash().unwrap();
    assert_eq!(trash.len(), 2);
    assert!(trash.iter().any(|t| t.kind == RecordKind::Wiki));
    assert!(trash.iter().any(|t| t.kind == RecordKind::Raw));

    // Verify conversation + draft migrated cleanly to `state.db`.
    let convs = store.state_db().list_conversations(20).unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].title, "Architecture discussion");
    assert_eq!(convs[0].collection_id.as_deref(), Some("architecture"));
    assert!(store.state_db().read_draft("input").unwrap().is_some());
}
