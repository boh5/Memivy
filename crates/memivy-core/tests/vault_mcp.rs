use memivy_core::{
    vault::{
        CommitOpsRequest, OpAction, OpActor, VaultConfig, VaultError, VaultStore, WikiMutationOp,
        locks,
    },
    vault_mcp::*,
};
use std::{os::unix::fs::PermissionsExt, time::Duration};
use uuid::Uuid;

fn setup_mcp() -> (
    tempfile::TempDir,
    VaultStore,
    VaultMcpService,
    memivy_core::vault::VaultMcpSession,
) {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let vault_dir = dir.path().join("vault");
    std::fs::create_dir_all(&app_dir).unwrap();
    VaultConfig {
        vault_path: vault_dir.clone(),
    }
    .save(&app_dir)
    .unwrap();
    let store = VaultStore::open(&app_dir, Some(&vault_dir), true).unwrap();
    let (service, session) = VaultMcpService::open_for_dir(&app_dir).unwrap();
    (dir, store, service, session)
}

#[test]
fn memory_capture_writes_only_raw_surfaces_in_recent_pending_and_is_immediately_searchable() {
    let (_dir, store, mcp, _session) = setup_mcp();
    let index_before = store.read_index().unwrap();

    let req_id = Uuid::new_v4().to_string();
    let capture_args = McpCaptureArgs {
        request_id: req_id.clone(),
        title: "Offline storage decision".into(),
        context: Some("Decided for Memivy v0.2: pure local Markdown vault.".into()),
        text: "I decided to drop vector RAG completely and keep everything in ~/Memivy.".into(),
        source_app: "Claude Code".into(),
        project: Some("memivy".into()),
        session_uri: Some("https://claude.ai/chat/example".into()),
    };

    let receipt = mcp.memory_capture(&capture_args).unwrap();
    assert_eq!(receipt.action, "raw_captured");
    assert_eq!(receipt.compile_status, "pending");
    assert!(receipt.searchable_now);
    assert!(receipt.rel_path.starts_with("raw/"));
    assert_eq!(receipt.citation, format!("memivy://raw/{}", receipt.raw_id));

    // NEVER mutates wiki/ or index.md!
    assert_eq!(store.read_index().unwrap(), index_before);
    assert!(
        store
            .list_wiki(&Default::default())
            .unwrap()
            .items
            .is_empty()
    );

    // Exact replay with same request_id returns same raw_id; altered payload returns RequestConflict.
    let replayed = mcp.memory_capture(&capture_args).unwrap();
    assert_eq!(replayed.raw_id, receipt.raw_id);
    let mut altered = capture_args.clone();
    altered.title = "Different title".into();
    assert_eq!(
        mcp.memory_capture(&altered).unwrap_err(),
        VaultError::RequestConflict
    );

    // Closed-app blind spot solved: wiki_index includes `recent_pending`!
    let idx = mcp.wiki_index(&McpWikiIndexArgs::default()).unwrap();
    assert_eq!(idx.pending_raw_count, 1);
    assert_eq!(idx.recent_pending.len(), 1);
    assert_eq!(idx.recent_pending[0].raw_id, receipt.raw_id);
    assert_eq!(
        idx.recent_pending[0].title.as_deref(),
        Some("Offline storage decision")
    );

    // Immediately searchable via wiki_search(scope="all") and readable via wiki_read(raw_paths)!
    let found = mcp
        .wiki_search(&McpWikiSearchArgs {
            queries: vec!["vector RAG".into()],
            project: Some("memivy".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(found.items.len(), 1);
    assert_eq!(found.items[0].kind, "raw");
    assert_eq!(found.items[0].compile_status.as_deref(), Some("pending"));

    let read = mcp
        .wiki_read(&McpWikiReadArgs {
            rel_paths: vec![],
            raw_paths: vec![receipt.rel_path.clone()],
            max_total_chars: None,
        })
        .unwrap();
    assert_eq!(read.raws.len(), 1);
    assert!(read.raws[0].text.contains("drop vector RAG"));
}

#[test]
fn wiki_read_and_wiki_index_serve_full_compiled_pages_and_respect_kill_switch() {
    let (_dir, store, mcp, _session) = setup_mcp();
    store
        .save_collection(None, "Architecture", "System architecture notes")
        .unwrap();
    let rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Create architecture page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("memivy-arch".into()),
                title: "Memivy Architecture".into(),
                summary: "Local-first Markdown wiki with 2PC undo.".into(),
                collections: vec!["architecture".into()],
                pinned: true,
                sources: vec![],
                body: "Full detailed specification exceeding 160 characters so external agents read the complete compiled knowledge page rather than truncated RAG snippets. Section 2: zero embeddings, pure FTS5 lexical search, deterministic index.md.".into(),
            }],
        })
        .unwrap();
    let page_path = rec.touched_paths[0].clone();
    let page = store.read_wiki(&page_path).unwrap();

    // Full page read by rel_path AND by page_id.
    let read = mcp
        .wiki_read(&McpWikiReadArgs {
            rel_paths: vec![page.record_key.id.clone(), "wiki/does-not-exist.md".into()],
            raw_paths: vec![],
            max_total_chars: Some(16_000),
        })
        .unwrap();
    assert_eq!(read.pages.len(), 1);
    assert_eq!(read.unavailable, vec!["wiki/does-not-exist.md"]);
    assert!(read.pages[0].body.contains("Section 2: zero embeddings"));
    assert_eq!(
        read.pages[0].citation,
        format!("memivy://wiki/{}", page.record_key.id)
    );

    // Kill switch (disabled + corrupt mcp.json) fails closed.
    locks::set_mcp_enabled(store.app_dir(), false).unwrap();
    assert_eq!(
        mcp.wiki_index(&McpWikiIndexArgs::default()).unwrap_err(),
        VaultError::McpDisabled
    );
    locks::set_mcp_enabled(store.app_dir(), true).unwrap();
    std::fs::write(store.app_dir().join("mcp.json"), "{corrupt").unwrap();
    assert_eq!(
        mcp.wiki_search(&McpWikiSearchArgs {
            queries: vec!["Memivy".into()],
            ..Default::default()
        })
        .unwrap_err(),
        VaultError::McpDisabled
    );
}

#[test]
fn mcp_reloads_on_live_vault_switch_and_handles_busy_write_lock_gracefully() {
    let (dir, store_a, mcp, _session) = setup_mcp();
    store_a
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed Vault A".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("vault-a-only".into()),
                title: "Vault A Page".into(),
                summary: "Only in A".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Vault A content.".into(),
            }],
        })
        .unwrap();

    // Establish the lazy MCP store on Vault A before simulating a concurrent app write lock.
    let initial_idx = mcp.wiki_index(&McpWikiIndexArgs::default()).unwrap();
    assert!(!initial_idx.sync_stale);
    assert_eq!(initial_idx.total_pages, 1);

    // Hold write.lock on Vault A -> read-only MCP returns `sync_stale: true` after ~150ms without failing!
    let _write_hold =
        locks::vault_write_lock(store_a.vault_local_dir(), Duration::from_secs(1)).unwrap();
    let stale_idx = mcp.wiki_index(&McpWikiIndexArgs::default()).unwrap();
    assert!(stale_idx.sync_stale);
    assert_eq!(stale_idx.total_pages, 1);
    drop(_write_hold);

    // Switch active vault in vault.json to Vault B while MCP service stays alive.
    let vault_b_dir = dir.path().join("vault-b");
    let store_b = VaultStore::open(store_a.app_dir(), Some(&vault_b_dir), true).unwrap();
    store_b
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed Vault B".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("vault-b-only".into()),
                title: "Vault B Page".into(),
                summary: "Only in B".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Vault B content.".into(),
            }],
        })
        .unwrap();
    VaultConfig {
        vault_path: vault_b_dir.clone(),
    }
    .save(store_a.app_dir())
    .unwrap();

    // Next MCP call transparently switches to Vault B!
    let idx_b = mcp.wiki_index(&McpWikiIndexArgs::default()).unwrap();
    assert!(!idx_b.sync_stale);
    assert_eq!(idx_b.pages.len(), 1);
    assert_eq!(idx_b.pages[0].title, "Vault B Page");
}

#[test]
fn mcp_reports_vault_permission_denied_when_vault_dir_is_unreadable() {
    let (_dir, store, mcp, _session) = setup_mcp();
    let vault_root = store.vault_root().to_path_buf();
    let orig_mode = std::fs::metadata(&vault_root).unwrap().permissions().mode();
    // Skip assertion if running as root (which bypasses 0o000 permissions).
    std::fs::set_permissions(&vault_root, std::fs::Permissions::from_mode(0o000)).unwrap();
    let err = mcp.wiki_index(&McpWikiIndexArgs::default());
    std::fs::set_permissions(&vault_root, std::fs::Permissions::from_mode(orig_mode)).unwrap();
    if let Err(e) = err {
        assert_eq!(e, VaultError::PermissionDenied);
        assert_eq!(e.code(), "vault_permission_denied");
    }
}

#[test]
fn prod_mcp_with_memivy_data_dir_resolves_to_home_memivy_not_app_support_vault() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let prod_app = home.join("Library/Application Support/com.memivy.app");
    let prod_upper = home.join("Library/Application Support/COM.MEMIVY.APP");
    let dev_app = home.join("Library/Application Support/com.memivy.app.dev");
    let qa_app = dir.path().join("qa-isolated");
    std::fs::create_dir_all(&prod_app).unwrap();
    std::fs::create_dir_all(&dev_app).unwrap();
    std::fs::create_dir_all(&qa_app).unwrap();

    // Standard prod app_dir (even with MEMIVY_DATA_DIR set by src-tauri/src/mcp.rs)
    // must NOT be treated as QA-isolated; fallback Vault must be ~/Memivy!
    assert!(!is_qa_isolated_app_dir(&prod_app, &home));
    assert_eq!(
        resolve_default_vault_for_mcp(&prod_app, &home),
        home.join("Memivy")
    );
    assert!(!is_qa_isolated_app_dir(&prod_upper, &home));
    assert_eq!(
        resolve_default_vault_for_mcp(&prod_upper, &home),
        home.join("Memivy")
    );

    // Dev and custom QA MEMIVY_DATA_DIR stay isolated in <app_dir>/vault.
    assert_eq!(
        resolve_default_vault_for_mcp(&dev_app, &home),
        dev_app.join("vault")
    );
    assert!(is_qa_isolated_app_dir(&qa_app, &home));
    assert_eq!(
        resolve_default_vault_for_mcp(&qa_app, &home),
        qa_app.join("vault")
    );
}

#[test]
fn mcp_startup_is_lazy_respects_disabled_without_creating_vault_and_survives_tcc_denied() {
    // 1. Disabled mcp.json: opening VaultMcpService + failing tool calls NEVER create the Vault!
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app-disabled");
    let vault_dir = dir.path().join("never-created-vault");
    std::fs::create_dir_all(&app_dir).unwrap();
    VaultConfig {
        vault_path: vault_dir.clone(),
    }
    .save(&app_dir)
    .unwrap();
    locks::set_mcp_enabled(&app_dir, false).unwrap();

    let (service, _session) = VaultMcpService::open_for_dir(&app_dir).unwrap();
    assert!(
        !vault_dir.exists(),
        "Opening disabled MCP service must not create vault directories"
    );
    assert_eq!(
        service
            .wiki_index(&McpWikiIndexArgs::default())
            .unwrap_err(),
        VaultError::McpDisabled
    );
    assert!(
        !vault_dir.exists(),
        "Disabled MCP tool call must fail before touching the vault"
    );

    // 2. TCC-denied (0o000) vault: opening VaultMcpService STILL succeeds so handshake/tools/list
    //    never crash, while tool calls return structured `vault_permission_denied`!
    let dir2 = tempfile::tempdir().unwrap();
    let app2 = dir2.path().join("app-tcc");
    let locked_vault = dir2.path().join("locked-vault");
    std::fs::create_dir_all(&app2).unwrap();
    std::fs::create_dir_all(&locked_vault).unwrap();
    VaultConfig {
        vault_path: locked_vault.clone(),
    }
    .save(&app2)
    .unwrap();
    let orig_mode = std::fs::metadata(&locked_vault)
        .unwrap()
        .permissions()
        .mode();
    std::fs::set_permissions(&locked_vault, std::fs::Permissions::from_mode(0o000)).unwrap();

    let opened = VaultMcpService::open_for_dir(&app2);
    assert!(
        opened.is_ok(),
        "MCP startup must succeed on TCC-denied vault so initialize/tools/list still work"
    );
    let (svc2, _sess2) = opened.unwrap();
    let call_res = svc2.wiki_index(&McpWikiIndexArgs::default());
    std::fs::set_permissions(&locked_vault, std::fs::Permissions::from_mode(orig_mode)).unwrap();
    if let Err(err) = call_res {
        assert_eq!(err, VaultError::PermissionDenied);
        assert_eq!(err.code(), "vault_permission_denied");
    }
}
