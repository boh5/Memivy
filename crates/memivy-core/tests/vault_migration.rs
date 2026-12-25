//! End-to-end lossless migration test from a synthetic Memivy v0.1.14 (Schema 3) SQLite
//! `memivy.db` fixture to the clean-sheet LLM Wiki `VaultStore`.
use memivy_core::{
    model_cache,
    vault::{
        RawListQuery, RawOrigin, RecordKind, VaultError, VaultStore, WikiListQuery,
        detect_legacy_db, migrate_legacy_db,
    },
};
use rusqlite::{Connection, params};
use serde_json::json;
use std::{fs, path::Path};
use uuid::Uuid;

const LEGACY_SCHEMA_3_SQL: &str = r#"
PRAGMA application_id = 0x4d454d59;
PRAGMA user_version = 3;

CREATE TABLE collections (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    archived INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL
);

CREATE TABLE captures (
    id TEXT PRIMARY KEY NOT NULL,
    request_id TEXT NOT NULL UNIQUE,
    fingerprint BLOB NOT NULL,
    text TEXT,
    source TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE capture_state (
    capture_id TEXT PRIMARY KEY NOT NULL,
    availability TEXT NOT NULL DEFAULT 'active',
    understanding TEXT NOT NULL DEFAULT 'pending',
    trash_owner TEXT
);

CREATE TABLE memories (
    id TEXT PRIMARY KEY NOT NULL,
    current_version_id TEXT,
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE memory_versions (
    id TEXT PRIMARY KEY NOT NULL,
    memory_id TEXT NOT NULL,
    parent_id TEXT,
    title TEXT,
    body TEXT,
    actor TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE version_captures (
    version_id TEXT NOT NULL,
    capture_id TEXT NOT NULL,
    PRIMARY KEY(version_id, capture_id)
);

CREATE TABLE record_pins (
    kind TEXT NOT NULL,
    record_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY(kind, record_id)
);

CREATE TABLE collection_entries (
    collection_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    record_id TEXT NOT NULL,
    PRIMARY KEY(collection_id, kind, record_id)
);

CREATE TABLE conversations (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL,
    draft TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    summary TEXT NOT NULL DEFAULT '',
    summary_through_seq INTEGER NOT NULL DEFAULT 0,
    title_generated INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE conversation_collections (
    conversation_id TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    PRIMARY KEY(conversation_id, collection_id)
);

CREATE TABLE turns (
    id TEXT PRIMARY KEY NOT NULL,
    conversation_id TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    input_origin TEXT,
    follow_ups TEXT NOT NULL DEFAULT '[]',
    progress TEXT
);

CREATE TABLE messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    turn_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    role TEXT NOT NULL,
    text TEXT NOT NULL,
    status TEXT NOT NULL,
    error_code TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE message_citations (
    message_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    source_id TEXT NOT NULL,
    cited INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY(message_id, kind, source_id)
);

CREATE TABLE workspace_drafts (
    key TEXT PRIMARY KEY NOT NULL,
    payload TEXT NOT NULL
);
"#;

fn create_legacy_db(app_dir: &Path) -> Connection {
    fs::create_dir_all(app_dir).unwrap();
    let conn = Connection::open(app_dir.join("memivy.db")).unwrap();
    conn.execute_batch(LEGACY_SCHEMA_3_SQL).unwrap();
    conn
}

#[test]
fn lossless_v0114_schema3_sqlite_migration_preserves_all_data_and_cleans_only_embedding_cache() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let model_cache_root = dir.path().join("caches/com.memivy.app/models");
    let target_vault = dir.path().join("Memivy");

    // 1. Seed a synthetic legacy v0.1.14 Schema 3 SQLite library (`memivy.db`).
    let conn = create_legacy_db(&app_dir);

    let col_work = Uuid::new_v4().to_string();
    let col_arch = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO collections(id, name, description, archived, revision, created_at) VALUES(?1, ?2, ?3, 0, 1, 1000)",
        params![col_work, "工作项目", "Work notes & decisions"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO collections(id, name, description, archived, revision, created_at) VALUES(?1, ?2, ?3, 0, 1, 1001)",
        params![col_arch, "Architecture", "System architecture"],
    )
    .unwrap();

    // Active user capture + multi-version edited memory + pinned + 2 collections
    let cap1_id = Uuid::new_v4().to_string();
    let mem1_id = Uuid::new_v4().to_string();
    let ver1_id = Uuid::new_v4().to_string();
    let ver2_id = Uuid::new_v4().to_string();
    let ver3_id = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO captures(id, request_id, fingerprint, text, source, created_at) VALUES(?1, ?2, X'01', ?3, ?4, 1700000001000)",
        params![
            cap1_id,
            Uuid::new_v4().to_string(),
            "Decided to move Memivy to a clean-sheet Markdown folder.",
            json!({"kind":"user","app":"Memivy","project":"memivy","uri":null}).to_string()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO capture_state(capture_id, availability, understanding) VALUES(?1, 'active', 'attached')",
        [&cap1_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memories(id, current_version_id, state, created_at, updated_at) VALUES(?1, ?2, 'active', 1700000001000, 1700000003000)",
        params![mem1_id, ver3_id],
    )
    .unwrap();
    for (vid, parent, title, body, reason, ts) in [
        (
            &ver1_id,
            None,
            "Decided to move Memivy",
            "Decided to move Memivy to a clean-sheet Markdown folder.",
            "create",
            1700000001000i64,
        ),
        (
            &ver2_id,
            Some(ver1_id.as_str()),
            "Memivy 架构决策",
            "确定采用本地 Markdown Vault + FTS5 缓存，放弃向量 RAG。",
            "edit",
            1700000002000,
        ),
        (
            &ver3_id,
            Some(ver2_id.as_str()),
            "Memivy 架构决策",
            "确定采用本地 Markdown Vault + FTS5 缓存 + CAS 撤销，放弃向量 RAG。",
            "edit",
            1700000003000,
        ),
    ] {
        conn.execute(
            "INSERT INTO memory_versions(id, memory_id, parent_id, title, body, actor, reason, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, 'user', ?6, ?7)",
            params![vid, mem1_id, parent, title, body, reason, ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO version_captures(version_id, capture_id) VALUES(?1, ?2)",
            params![vid, cap1_id],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO record_pins(kind, record_id, created_at) VALUES('memory', ?1, 1700000003000)",
        [&mem1_id],
    )
    .unwrap();
    for col in [&col_work, &col_arch] {
        conn.execute(
            "INSERT INTO collection_entries(collection_id, kind, record_id) VALUES(?1, 'memory', ?2)",
            params![col, mem1_id],
        )
        .unwrap();
    }

    // MCP / Agent capture
    let cap2_id = Uuid::new_v4().to_string();
    let mem2_id = Uuid::new_v4().to_string();
    let ver2_only = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO captures(id, request_id, fingerprint, text, source, created_at) VALUES(?1, ?2, X'02', ?3, ?4, 1700000004000)",
        params![
            cap2_id,
            Uuid::new_v4().to_string(),
            "I prefer dark mode OFF and Miro white/yellow styling.",
            json!({"kind":"agent","app":"Claude Code","project":"memivy","uri":null}).to_string()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO capture_state(capture_id, availability, understanding) VALUES(?1, 'active', 'attached')",
        [&cap2_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memories(id, current_version_id, state, created_at, updated_at) VALUES(?1, ?2, 'active', 1700000004000, 1700000004000)",
        params![mem2_id, ver2_only],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, parent_id, title, body, actor, reason, created_at) VALUES(?1, ?2, NULL, 'UI Preference', 'User prefers Miro white/yellow styling.', 'ai', 'create', 1700000004000)",
        params![ver2_only, mem2_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO version_captures(version_id, capture_id) VALUES(?1, ?2)",
        params![ver2_only, cap2_id],
    )
    .unwrap();

    // Imported file (`Origin::Imported`)
    let cap3_id = Uuid::new_v4().to_string();
    let mem3_id = Uuid::new_v4().to_string();
    let ver3_only = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO captures(id, request_id, fingerprint, text, source, created_at) VALUES(?1, ?2, X'03', ?3, ?4, 1700000005000)",
        params![
            cap3_id,
            Uuid::new_v4().to_string(),
            "Benchmark notes from external blog: SQLite FTS5 trigram.",
            json!({"kind":"imported","file_name":"external-research.md"}).to_string()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO capture_state(capture_id, availability, understanding) VALUES(?1, 'active', 'attached')",
        [&cap3_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memories(id, current_version_id, state, created_at, updated_at) VALUES(?1, ?2, 'active', 1700000005000, 1700000005000)",
        params![mem3_id, ver3_only],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, parent_id, title, body, actor, reason, created_at) VALUES(?1, ?2, NULL, 'external-research', 'Benchmark notes from external blog: SQLite FTS5 trigram.', 'user', 'create', 1700000005000)",
        params![ver3_only, mem3_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO version_captures(version_id, capture_id) VALUES(?1, ?2)",
        params![ver3_only, cap3_id],
    )
    .unwrap();

    // Trashed memory + trashed capture
    let cap4_id = Uuid::new_v4().to_string();
    let mem4_id = Uuid::new_v4().to_string();
    let ver4_only = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO captures(id, request_id, fingerprint, text, source, created_at) VALUES(?1, ?2, X'04', ?3, ?4, 1700000006000)",
        params![
            cap4_id,
            Uuid::new_v4().to_string(),
            "Temporary draft note moved to trash.",
            json!({"kind":"user","app":"Memivy","project":null,"uri":null}).to_string()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO capture_state(capture_id, availability, understanding) VALUES(?1, 'trashed', 'attached')",
        [&cap4_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memories(id, current_version_id, state, created_at, updated_at) VALUES(?1, ?2, 'trashed', 1700000006000, 1700000006000)",
        params![mem4_id, ver4_only],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, parent_id, title, body, actor, reason, created_at) VALUES(?1, ?2, NULL, 'Temporary draft', 'Temporary draft note moved to trash.', 'user', 'create', 1700000006000)",
        params![ver4_only, mem4_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO version_captures(version_id, capture_id) VALUES(?1, ?2)",
        params![ver4_only, cap4_id],
    )
    .unwrap();

    // Conversation + workspace draft
    let conv_id = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO conversations(id, title, draft, created_at, updated_at, summary, summary_through_seq, title_generated)
         VALUES(?1, 'Architecture discussion', '', 1700000007000, 1700000007000, '', 0, 0)",
        [&conv_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversation_collections(conversation_id, collection_id) VALUES(?1, ?2)",
        params![conv_id, col_arch],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO workspace_drafts(key, payload) VALUES('input', ?1)",
        [json!({"key":"input","request_id":Uuid::new_v4().to_string(),"title":"","body":"Unsaved quick thought"}).to_string()],
    )
    .unwrap();
    drop(conn);

    // Synthetic obsolete Qwen3-Embedding cache + preserved Qwen3-ASR speech cache.
    let emb_dir = model_cache_root.join(model_cache::OBSOLETE_EMBEDDING_REPO_DIR);
    let asr_dir = model_cache_root.join("models--ggml-org--Qwen3-ASR-0.6B-GGUF");
    fs::create_dir_all(&emb_dir).unwrap();
    fs::create_dir_all(&asr_dir).unwrap();
    fs::write(emb_dir.join("embedding.gguf"), vec![0u8; 4096]).unwrap();
    fs::write(asr_dir.join("speech.gguf"), vec![1u8; 2048]).unwrap();

    // 2. Detect legacy DB before migration.
    let detected = detect_legacy_db(&app_dir, Some(&model_cache_root));
    assert_eq!(detected.status, "ready_to_migrate");
    assert_eq!(detected.counts.as_ref().unwrap().memories, 3);
    assert_eq!(detected.obsolete_embedding_cache_bytes, 4096);

    // 3. Execute zero-LLM lossless migration.
    let result = migrate_legacy_db(&app_dir, &target_vault, true, Some(&model_cache_root)).unwrap();
    assert_eq!(result.migrated_wiki, 3);
    assert_eq!(result.migrated_raw, 3);
    assert!(result.migrated_versions >= 5);
    assert_eq!(result.migrated_trash, 2);
    assert_eq!(result.migrated_conversations, 1);
    assert!(result.backup_path.is_file());
    assert!(!app_dir.join("memivy.db").exists());
    assert_eq!(result.freed_embedding_cache_bytes, 4096);
    assert!(!emb_dir.exists());
    assert!(asr_dir.join("speech.gguf").is_file());

    let after_detect = detect_legacy_db(&app_dir, Some(&model_cache_root));
    assert_eq!(after_detect.status, "migrated");

    // 4. Open migrated Vault via `VaultStore` and verify every single artifact.
    let store = VaultStore::open(&app_dir, None, false).unwrap();
    let wiki_page = store.list_wiki(&WikiListQuery::default()).unwrap();
    assert_eq!(wiki_page.items.len(), 3);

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

    let imp_item = wiki_page
        .items
        .iter()
        .find(|w| w.has_imported)
        .expect("migrated imported memory");
    assert!(imp_item.has_imported);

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

    let trash = store.list_trash().unwrap();
    assert_eq!(trash.len(), 2);
    assert!(trash.iter().any(|t| t.kind == RecordKind::Wiki));
    assert!(trash.iter().any(|t| t.kind == RecordKind::Raw));

    let convs = store.state_db().list_conversations(20).unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].title, "Architecture discussion");
    assert_eq!(convs[0].collection_id.as_deref(), Some("architecture"));
    assert!(store.state_db().read_draft("input").unwrap().is_some());
}

#[test]
fn first_launch_migration_accepts_fresh_empty_vault_rewrites_chat_citations_and_undoes_latest_version()
 {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let target_vault = dir.path().join("Memivy");

    let conn = create_legacy_db(&app_dir);
    let cap_id = Uuid::new_v4().to_string();
    let mem_id = Uuid::new_v4().to_string();
    let ver1_id = Uuid::new_v4().to_string();
    let ver2_id = Uuid::new_v4().to_string();
    let conv_id = Uuid::new_v4().to_string();
    let turn_id = Uuid::new_v4().to_string();
    let msg_id = Uuid::new_v4().to_string();

    conn.execute(
        "INSERT INTO captures(id, request_id, fingerprint, text, source, created_at) VALUES(?1, ?2, X'01', ?3, ?4, 1700000010000)",
        params![
            cap_id,
            Uuid::new_v4().to_string(),
            "Original user statement about Rust vault.",
            json!({"kind":"user","app":"Memivy","project":"memivy","uri":null}).to_string()
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO capture_state(capture_id, availability, understanding) VALUES(?1, 'active', 'attached')",
        [&cap_id],
    )
    .unwrap();
    // Skew `memories.updated_at` vs `memory_versions.created_at`.
    conn.execute(
        "INSERT INTO memories(id, current_version_id, state, created_at, updated_at) VALUES(?1, ?2, 'active', 1700000010000, 1700000075000)",
        params![mem_id, ver2_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, parent_id, title, body, actor, reason, created_at)
         VALUES(?1, ?2, NULL, 'Vault Design', 'Original user statement about Rust vault.', 'user', 'create', 1700000010000)",
        params![ver1_id, mem_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_versions(id, memory_id, parent_id, title, body, actor, reason, created_at)
         VALUES(?1, ?2, ?3, 'Vault Design', 'Updated body for v2.', 'user', 'edit', 1700000015000)",
        params![ver2_id, mem_id, ver1_id],
    )
    .unwrap();
    for vid in [&ver1_id, &ver2_id] {
        conn.execute(
            "INSERT INTO version_captures(version_id, capture_id) VALUES(?1, ?2)",
            params![vid, cap_id],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO conversations(id, title, draft, created_at, updated_at, summary, summary_through_seq, title_generated)
         VALUES(?1, 'Citation test', '', 1700000010000, 1700000015000, '', 0, 0)",
        [&conv_id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO turns(id, conversation_id, fingerprint) VALUES(?1, ?2, X'01')",
        params![turn_id, conv_id],
    )
    .unwrap();
    let text = format!(
        "See [Vault](memivy://source/version/{ver2_id}) and [Raw](memivy://source/capture/{cap_id})."
    );
    conn.execute(
        "INSERT INTO messages(id, turn_id, conversation_id, role, text, status, created_at)
         VALUES(?1, ?2, ?3, 'assistant', ?4, 'complete', 1000)",
        params![msg_id, turn_id, conv_id, text],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_citations(message_id, kind, source_id, cited) VALUES(?1, 'version', ?2, 1)",
        params![msg_id, ver2_id],
    )
    .unwrap();
    drop(conn);

    // Simulate real first-launch sequence: `VaultStore::open()` initializes an empty Vault FIRST.
    let fresh_store = VaultStore::open(&app_dir, Some(&target_vault), true).unwrap();
    let fresh_vault_id = fresh_store.vault_id().to_owned();
    drop(fresh_store);

    let res = migrate_legacy_db(&app_dir, &target_vault, false, None).unwrap();
    assert_eq!(res.migrated_wiki, 1);
    assert_eq!(res.migrated_raw, 1);

    let store = VaultStore::open(&app_dir, Some(&target_vault), true).unwrap();
    assert_eq!(store.vault_id(), fresh_vault_id);

    let msgs = store.state_db().conversation_messages(&conv_id).unwrap();
    assert_eq!(msgs.len(), 1);
    assert!(!msgs[0].text.contains("memivy://source/"));
    assert!(msgs[0].text.contains("memivy://wiki/pg_"));
    assert!(msgs[0].text.contains("memivy://raw/"));

    let wiki = store.list_wiki(&WikiListQuery::default()).unwrap();
    let page_rel = &wiki.items[0].record_key.rel_path;
    let history = store.page_history(page_rel, 10).unwrap();
    assert_eq!(history.len(), 2);
    let undo = store.undo_op(&history[0].op_id).unwrap();
    assert!(undo.conflicts.is_empty());
    assert!(undo.receipt.is_some());
    assert!(
        store
            .read_wiki(page_rel)
            .unwrap()
            .body
            .contains("Original user statement")
    );

    let dummy_db = app_dir.join("memivy.db");
    fs::copy(&res.backup_path, &dummy_db).unwrap();
    assert_eq!(
        migrate_legacy_db(&app_dir, &target_vault, false, None).unwrap_err(),
        VaultError::DestinationExists
    );
}
