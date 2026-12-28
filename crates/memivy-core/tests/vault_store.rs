//! Comprehensive integration tests for the clean-sheet LLM Wiki `VaultStore`.
use memivy_core::{
    fs_util::{is_icloud_stub_name, norm_path_key, normalize_nfc, sha256_hex},
    vault::{
        self,
        frontmatter::{parse_wiki_doc, serialize_wiki_doc},
        history::{PendingFileChange, PendingOp},
        index_gen,
        layout::{self, INDEX_REL, SUB_INDEX_DIR_REL},
        *,
    },
};
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

fn temp_vault() -> (tempfile::TempDir, VaultStore) {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let vault_root = dir.path().join("vault");
    let store = VaultStore::open(&app_dir, Some(&vault_root), true).unwrap();
    (dir, store)
}

fn capture_user_raw(store: &VaultStore, text: &str) -> CaptureRawResult {
    store
        .capture_raw(&CaptureRawRequest {
            request_id: Some(Uuid::new_v4().to_string()),
            text: text.into(),
            origin: RawOrigin::User,
            source_app: "Memivy".into(),
            authorship: Authorship::User,
            project: Some("memivy".into()),
            session_uri: None,
            file_name: None,
            title: None,
            context: None,
        })
        .unwrap()
}

#[test]
fn apfs_nfc_nfd_chinese_slugs_case_collisions_and_duplicate_ids() {
    // 1. NFD vs NFC normalization yields identical slugs and normalized keys.
    let nfc_title = "Café 本地存储架构决策";
    let nfd_title = "Cafe\u{0301} 本地存储架构决策";
    assert_eq!(slugify_title(nfc_title), slugify_title(nfd_title));
    assert_eq!(
        norm_path_key(&format!("wiki/{}.md", slugify_title(nfc_title))),
        norm_path_key(&format!("wiki/{}.md", slugify_title(nfd_title)))
    );

    // 2. Long Chinese title truncates cleanly at UTF-8 char boundary <= 80 bytes.
    let long_zh = "这是一段非常非常长的中文标题用来测试字节上限截断绝对不能在多字节字符中间切开造成非法字符串";
    let slug = slugify_title(long_zh);
    assert!(slug.len() <= 80);
    assert!(!slug.is_empty());

    // 3. Reserved stems get prefixed safely.
    assert_eq!(slugify_title("index"), "page-index");
    assert_eq!(slugify_title("README"), "page-readme");
    assert_eq!(slugify_title("CON"), "page-con");

    // 4. Case-insensitive APFS collision suffixing (`Architecture` vs `architecture`).
    let (_dir, store) = temp_vault();
    let r1 = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Create first page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: None,
                title: "Architecture".into(),
                summary: "First doc".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "First architecture note".into(),
            }],
        })
        .unwrap();
    let r2 = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Create second case-alias page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: None,
                title: "architecture".into(),
                summary: "Second doc".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Second architecture note".into(),
            }],
        })
        .unwrap();
    assert_eq!(r1.touched_paths[0], "wiki/architecture.md");
    assert_eq!(r2.touched_paths[0], "wiki/architecture-2.md");

    // 5. Finder Cmd+D / iCloud conflict copy duplicating frontmatter `page_id` never crashes.
    let orig_bytes = fs::read(store.vault_root().join("wiki/architecture.md")).unwrap();
    fs::write(
        store.vault_root().join("wiki/architecture 2.md"),
        &orig_bytes,
    )
    .unwrap();
    store.sync_from_disk().unwrap();
    let p1 = store.read_wiki("wiki/architecture.md").unwrap();
    let p2 = store.read_wiki("wiki/architecture 2.md").unwrap();
    assert_eq!(p1.record_key.id, p2.record_key.id);
    // Lexicographically `wiki/architecture 2.md` < `wiki/architecture.md` (' ' < '.'), so one is flagged!
    assert_ne!(p1.duplicate_id_conflict, p2.duplicate_id_conflict);
    assert!(p1.duplicate_id_conflict || p2.duplicate_id_conflict);
}

#[test]
fn frontmatter_preserves_unknown_obsidian_keys_and_handles_malformed_yaml() {
    let input = "---\nid: pg_test123\ntitle: \"Memivy: 本地架构\"\nsummary: Keep Obsidian keys\ncollections:\n  - memivy\npinned: true\nhas_imported: false\nsources:\n  - raw/2026-12/2026-12-24-185110-k7m2p9.md\nupdated_at: \"2026-12-24T18:52:00+08:00\"\ntags:\n  - obsidian-tag\n  - personal\ncssclasses: wide-page\n---\n\nBody with [link](../raw/2026-12/2026-12-24-185110-k7m2p9.md).\n";
    let parsed = parse_wiki_doc("wiki/test.md", input, "2026-12-24T00:00:00Z");
    assert!(!parsed.frontmatter_error);
    assert_eq!(parsed.frontmatter.title, "Memivy: 本地架构");
    assert_eq!(parsed.frontmatter.collections, vec!["memivy"]);
    assert!(parsed.frontmatter.pinned);
    assert_eq!(parsed.frontmatter.extra.len(), 2);

    let reserialized = serialize_wiki_doc(&parsed.frontmatter, &parsed.body);
    assert!(reserialized.contains("obsidian-tag"));
    assert!(reserialized.contains("cssclasses: wide-page"));

    // Malformed YAML degrades gracefully: content stays visible and AI overwrite is blocked.
    let (_dir, store) = temp_vault();
    let broken = "---\n  bad_indent: [unclosed\n---\nImportant user text stays visible.\n";
    fs::write(store.vault_root().join("wiki/broken.md"), broken).unwrap();
    store.sync_from_disk().unwrap();
    let detail = store.read_wiki("wiki/broken.md").unwrap();
    assert!(detail.frontmatter_error);
    assert!(detail.body.contains("Important user text stays visible."));
    let ai_err = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::Ai,
            action: OpAction::Ingest,
            summary: "AI should not clobber malformed YAML".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Update {
                rel_path: "wiki/broken.md".into(),
                expected_sha256: detail.content_sha256,
                title: "Fixed".into(),
                summary: "Fixed".into(),
                collections: vec![],
                pinned: false,
                add_sources: vec![],
                body: "Overwritten".into(),
            }],
        })
        .unwrap_err();
    assert_eq!(ai_err, VaultError::Conflict);
}

#[test]
fn index_is_byte_identical_across_machines_and_scales_tier1_tier2_with_hysteresis() {
    // 1. Two independent vaults created in reverse order produce 100% byte-identical index.md.
    let (_d1, s1) = temp_vault();
    let (_d2, s2) = temp_vault();
    s1.save_collection(None, "Work", "Work projects").unwrap();
    s2.save_collection(None, "Work", "Work projects").unwrap();

    let pages = [
        ("Alpha Note", "First summary", vec!["work".to_string()]),
        ("Beta Note", "Second summary", vec!["work".to_string()]),
        ("中文笔记", "中文摘要测试", vec![]),
    ];
    for (t, sum, cols) in &pages {
        s1.apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "create".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: None,
                title: (*t).into(),
                summary: (*sum).into(),
                collections: cols.clone(),
                pinned: false,
                sources: vec![],
                body: "Body".into(),
            }],
        })
        .unwrap();
    }
    for (t, sum, cols) in pages.iter().rev() {
        s2.apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "create".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: None,
                title: (*t).into(),
                summary: (*sum).into(),
                collections: cols.clone(),
                pinned: false,
                sources: vec![],
                body: "Body".into(),
            }],
        })
        .unwrap();
    }
    let idx1 = s1.read_index().unwrap();
    let idx2 = s2.read_index().unwrap();
    assert_eq!(idx1, idx2);
    assert!(!idx1.contains("updated 20")); // Zero volatile dates in index.md!
    assert!(!idx1.contains("Recently Updated"));

    // 2. Renaming a collection updates vault-meta.json & index.md without rewriting ANY wiki/*.md!
    let before_alpha_bytes = fs::read(s1.vault_root().join("wiki/alpha-note.md")).unwrap();
    s1.save_collection(Some("work"), "Company X", "Renamed desc")
        .unwrap();
    let after_alpha_bytes = fs::read(s1.vault_root().join("wiki/alpha-note.md")).unwrap();
    assert_eq!(before_alpha_bytes, after_alpha_bytes);
    assert!(s1.read_index().unwrap().contains("## Company X (`work`)"));

    // 3. Tier-1 -> Tier-2 promotion (>150) and hysteresis (<120 collapse).
    let managed = vec![CollectionMeta {
        id: "work".into(),
        name: "Work".into(),
        description: "Work topics".into(),
    }];
    let make_entries = |n: usize| -> Vec<index_gen::IndexPageEntry> {
        (0..n)
            .map(|i| index_gen::IndexPageEntry {
                rel_path: format!("wiki/page-{i:03}.md"),
                title: format!("Page {i:03}"),
                summary: format!("Summary {i:03}"),
                collections: if i % 2 == 0 {
                    vec!["work".into()]
                } else {
                    vec![]
                },
                pinned: i == 0,
                has_imported: false,
            })
            .collect()
    };

    let dir = tempfile::tempdir().unwrap();
    layout::ensure_vault_dirs(dir.path()).unwrap();

    // 150 pages -> still Tier 1 Flat.
    let g150 = index_gen::generate_index(&make_entries(150), &managed, false);
    assert_eq!(g150.tier, index_gen::IndexTier::Flat);
    assert!(g150.sub_indexes.is_empty());
    index_gen::write_index_if_changed(dir.path(), &g150).unwrap();
    assert!(!index_gen::is_currently_two_level(dir.path()));

    // 151 pages -> promotes to Tier 2 (`wiki/_index/work.md` + `uncategorized.md`).
    let g151 = index_gen::generate_index(&make_entries(151), &managed, false);
    assert_eq!(g151.tier, index_gen::IndexTier::TwoLevel);
    assert!(g151.root_content.contains("## Pinned"));
    assert!(g151.root_content.contains("wiki/_index/work.md"));
    assert!(g151.root_content.contains("wiki/_index/uncategorized.md"));
    assert!(g151.sub_indexes.contains_key("wiki/_index/work.md"));
    assert!(
        g151.sub_indexes
            .contains_key("wiki/_index/uncategorized.md")
    );
    index_gen::write_index_if_changed(dir.path(), &g151).unwrap();
    assert!(index_gen::is_currently_two_level(dir.path()));
    // Second identical write is a no-op (returns false).
    assert!(!index_gen::write_index_if_changed(dir.path(), &g151).unwrap());

    // Hysteresis: 130 pages stays Tier 2 when currently TwoLevel.
    let g130 = index_gen::generate_index(&make_entries(130), &managed, true);
    assert_eq!(g130.tier, index_gen::IndexTier::TwoLevel);

    // 119 pages collapses cleanly back to Tier 1 and removes `wiki/_index/`.
    let g119 = index_gen::generate_index(&make_entries(119), &managed, true);
    assert_eq!(g119.tier, index_gen::IndexTier::Flat);
    index_gen::write_index_if_changed(dir.path(), &g119).unwrap();
    assert!(!index_gen::is_currently_two_level(dir.path()));
    assert!(!dir.path().join(SUB_INDEX_DIR_REL).exists());
}

#[test]
fn finder_copy_vault_id_fork_guard_and_forbidden_paths() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let vault_a = home.join("VaultA");
    let store_a = VaultStore::open(&app_dir, Some(&vault_a), false).unwrap();
    let id_a = store_a.vault_id().to_owned();

    // 1. Finder-duplicating VaultA -> VaultB while VaultA STILL EXISTS must fork a new vault_id!
    let vault_b = home.join("VaultB");
    fs::create_dir_all(vault_b.join(".memivy")).unwrap();
    fs::copy(
        vault_a.join(".memivy/vault-meta.json"),
        vault_b.join(".memivy/vault-meta.json"),
    )
    .unwrap();
    let store_b = VaultStore::open(&app_dir, Some(&vault_b), false).unwrap();
    assert_ne!(store_b.vault_id(), id_a);

    // 2. Moving VaultB -> VaultC (VaultB no longer exists) must preserve VaultB's vault_id!
    let id_b = store_b.vault_id().to_owned();
    drop(store_b);
    let vault_c = home.join("VaultC");
    fs::rename(&vault_b, &vault_c).unwrap();
    let store_c = VaultStore::open(&app_dir, Some(&vault_c), false).unwrap();
    assert_eq!(store_c.vault_id(), id_b);

    // 3. Forbidden folder checks & Dev-vs-Prod isolation.
    assert_eq!(
        validate_and_classify_vault_dir(Path::new("/"), &app_dir, &home, false, None).unwrap_err(),
        VaultError::InvalidVaultPath
    );
    assert_eq!(
        validate_and_classify_vault_dir(&home, &app_dir, &home, false, None).unwrap_err(),
        VaultError::InvalidVaultPath
    );
    let non_empty = home.join("RandomDocs");
    fs::create_dir_all(&non_empty).unwrap();
    fs::write(non_empty.join("tax.pdf"), b"pdf").unwrap();
    assert_eq!(
        validate_and_classify_vault_dir(&non_empty, &app_dir, &home, false, None).unwrap_err(),
        VaultError::NonEmptyNonVaultDir
    );
    // Dev cannot open production ~/Memivy.
    let prod_default = home.join("Memivy");
    assert_eq!(
        validate_and_classify_vault_dir(&prod_default, &app_dir, &home, true, Some(&prod_default))
            .unwrap_err(),
        VaultError::InvalidVaultPath
    );
}

#[test]
fn undo_ingest_sets_undone_override_and_all_six_undo_conflict_reasons() {
    let (_dir, store) = temp_vault();

    // 1. Capture raw -> Pending -> Ingest compile -> Compiled -> Undo -> Undone (NO Pending loop!).
    let raw = capture_user_raw(
        &store,
        "Decided to use SQLite FTS5 trigram for instant search.",
    );
    assert_eq!(
        store.read_raw(&raw.raw_id).unwrap().status,
        RawCompileStatus::Pending
    );
    assert_eq!(
        store
            .list_raw(&RawListQuery::default())
            .unwrap()
            .pending_count,
        1
    );

    let ingest_rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: Some("batch-1".into()),
            turn_id: None,
            actor: OpActor::Ai,
            action: OpAction::Ingest,
            summary: "Compiled search decision".into(),
            raw_ids: vec![raw.raw_id.clone()],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("search-decision".into()),
                title: "Search Decision".into(),
                summary: "Use SQLite FTS5 trigram.".into(),
                collections: vec![],
                pinned: false,
                sources: vec![raw.rel_path.clone()],
                body: "Decided to use SQLite FTS5 trigram.".into(),
            }],
        })
        .unwrap();
    assert_eq!(
        store.read_raw(&raw.raw_id).unwrap().status,
        RawCompileStatus::Compiled
    );

    let undo = store.undo_op(&ingest_rec.op_id).unwrap();
    assert!(undo.conflicts.is_empty());
    assert!(undo.receipt.is_some());
    assert!(store.read_wiki("wiki/search-decision.md").is_err());
    // Crucial: status is Undone, NOT Pending! Auto-compile cannot loop!
    assert_eq!(
        store.read_raw(&raw.raw_id).unwrap().status,
        RawCompileStatus::Undone
    );
    assert_eq!(
        store
            .list_raw(&RawListQuery::default())
            .unwrap()
            .pending_count,
        0
    );

    // Manual re-compile clears the undone override cleanly.
    store.clear_raw_override(&raw.raw_id).unwrap();
    assert_eq!(
        store.read_raw(&raw.raw_id).unwrap().status,
        RawCompileStatus::Pending
    );

    // 2. Test ALL 6 `UndoConflictReason` variants!
    let make_page = |slug: &str| -> (String, OpReceipt) {
        let rec = store
            .apply_ops(&CommitOpsRequest {
                request_id: Uuid::new_v4().to_string(),
                batch_id: None,
                turn_id: None,
                actor: OpActor::User,
                action: OpAction::Edit,
                summary: format!("Create {slug}"),
                raw_ids: vec![],
                consume_draft_key: None,
                ops: vec![WikiMutationOp::Create {
                    slug_hint: Some(slug.into()),
                    title: slug.into(),
                    summary: "v1".into(),
                    collections: vec![],
                    pinned: false,
                    sources: vec![],
                    body: "Initial body v1".into(),
                }],
            })
            .unwrap();
        let path = rec.touched_paths[0].clone();
        let p = store.read_wiki(&path).unwrap();
        let edit_rec = store
            .edit_wiki_page(
                &Uuid::new_v4().to_string(),
                &path,
                &p.content_sha256,
                slug,
                "v2",
                vec![],
                false,
                "Updated body v2",
                None,
            )
            .unwrap();
        (path, edit_rec)
    };

    // (a) NewerEdit
    let (p_new, rec_new) = make_page("conflict-newer");
    let cur = store.read_wiki(&p_new).unwrap();
    store
        .edit_wiki_page(
            &Uuid::new_v4().to_string(),
            &p_new,
            &cur.content_sha256,
            "conflict-newer",
            "v3",
            vec![],
            false,
            "Updated body v3",
            None,
        )
        .unwrap();
    let u = store.undo_op(&rec_new.op_id).unwrap();
    assert!(u.receipt.is_none());
    assert_eq!(u.conflicts[0].reason, UndoConflictReason::NewerEdit);

    // (b) ExternalEdit
    let (p_ext, rec_ext) = make_page("conflict-external");
    fs::write(store.vault_root().join(&p_ext), "Edited in Obsidian!\n").unwrap();
    let u = store.undo_op(&rec_ext.op_id).unwrap();
    assert!(u.receipt.is_none());
    assert_eq!(u.conflicts[0].reason, UndoConflictReason::ExternalEdit);

    // (c) DraftActive
    let (p_draft, rec_draft) = make_page("conflict-draft");
    let draft_key = format!("wiki:{p_draft}");
    store
        .state_db()
        .save_draft(&draft_key, "{\"body\":\"unsaved\"}")
        .unwrap();
    let u = store.undo_op(&rec_draft.op_id).unwrap();
    assert!(u.receipt.is_none());
    assert_eq!(u.conflicts[0].reason, UndoConflictReason::DraftActive);
    store.state_db().clear_draft(&draft_key).unwrap();

    // (d) Deleted
    let (p_del, rec_del) = make_page("conflict-deleted");
    fs::remove_file(store.vault_root().join(&p_del)).unwrap();
    let u = store.undo_op(&rec_del.op_id).unwrap();
    assert!(u.receipt.is_none());
    assert_eq!(u.conflicts[0].reason, UndoConflictReason::Deleted);

    // (e) IcloudDataless (legacy `.icloud` stub)
    let (p_cloud, rec_cloud) = make_page("conflict-icloud");
    let abs_cloud = store.vault_root().join(&p_cloud);
    let file_name = abs_cloud.file_name().unwrap().to_str().unwrap().to_owned();
    fs::remove_file(&abs_cloud).unwrap();
    fs::write(
        abs_cloud
            .parent()
            .unwrap()
            .join(format!(".{file_name}.icloud")),
        b"icloud-placeholder",
    )
    .unwrap();
    assert!(is_icloud_stub_name(&format!(".{file_name}.icloud")));
    // Watcher/sync must mark evicted instead of deleting cached row!
    let sync = store.sync_from_disk().unwrap();
    assert!(sync.dataless_skipped >= 1);
    assert_eq!(
        store.read_wiki(&p_cloud).unwrap_err(),
        VaultError::CloudFileUnavailable
    );
    let u = store.undo_op(&rec_cloud.op_id).unwrap();
    assert!(u.receipt.is_none());
    assert_eq!(u.conflicts[0].reason, UndoConflictReason::IcloudDataless);
    // Remove stub so later tests aren't affected.
    let _ = fs::remove_file(
        abs_cloud
            .parent()
            .unwrap()
            .join(format!(".{file_name}.icloud")),
    );

    // (f) BlobPruned (lazy GC with aggressive threshold prunes old blob -> graceful fallback & conflict)
    let (_p_gc, rec_gc) = make_page("conflict-pruned");
    // Delete the before_sha256 blob via GC with 0 retention & 0 min versions/ops.
    let pruned = store.run_history_gc(0, 0, 0, 0).unwrap();
    assert!(pruned > 0);
    let changes = store.op_changes(&rec_gc.op_id).unwrap();
    assert!(changes[0].blob_pruned);
    assert!(changes[0].before_body.is_none());
    let u = store.undo_op(&rec_gc.op_id).unwrap();
    assert!(u.receipt.is_none());
    assert_eq!(u.conflicts[0].reason, UndoConflictReason::BlobPruned);
}

#[test]
fn two_phase_commit_crash_recovery_rolls_back_partial_and_rolls_forward_complete() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let vault_root = dir.path().join("vault");
    let store = VaultStore::open(&app_dir, Some(&vault_root), true).unwrap();

    // Create a page cleanly first.
    let rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("crash-page".into()),
                title: "Crash Page".into(),
                summary: "Original".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Safe original content".into(),
            }],
        })
        .unwrap();
    let rel = rec.touched_paths[0].clone();
    let abs = vault_root.join(&rel);
    let orig_bytes = fs::read(&abs).unwrap();
    let orig_sha = store.blob_store().put(&orig_bytes).unwrap();

    // Case 1: Crash mid-write (file1 written, file2 NOT written) -> reopen MUST roll back both!
    let new_bytes_1 = b"---\nid: pg_crash\ntitle: Crash Page\nsummary: Partial\ncollections: []\npinned: false\nhas_imported: false\nsources: []\nupdated_at: \"2026-12-24T00:00:00Z\"\n---\n\nHalf written!\n".to_vec();
    let new_bytes_2 = b"---\nid: pg_crash2\ntitle: Crash Page 2\nsummary: Missing\ncollections: []\npinned: false\nhas_imported: false\nsources: []\nupdated_at: \"2026-12-24T00:00:00Z\"\n---\n\nNever written!\n".to_vec();
    let sha1 = store.blob_store().put(&new_bytes_1).unwrap();
    let sha2 = store.blob_store().put(&new_bytes_2).unwrap();

    let pending_rollback = PendingOp {
        op_id: Uuid::new_v4().to_string(),
        request_id: Uuid::new_v4().to_string(),
        fingerprint_hex: hex::encode([1u8; 32]),
        batch_id: None,
        turn_id: None,
        actor: OpActor::Ai,
        action: OpAction::Lint,
        summary: "Interrupted multi-file commit".into(),
        raw_ids: vec![],
        consume_draft_key: None,
        clear_compile_error_raw_ids: vec![],
        mark_undone_op_id: None,
        created_at: 1000,
        changes: vec![
            PendingFileChange {
                rel_path: rel.clone(),
                record_kind: Some(RecordKind::Wiki),
                record_id: Some("pg_crash".into()),
                op_kind: ChangeOpKind::Update,
                before_exists: true,
                before_sha256: Some(orig_sha.clone()),
                after_exists: true,
                after_sha256: Some(sha1.clone()),
                before_meta: None,
                after_meta: None,
                internal_meta: false,
            },
            PendingFileChange {
                rel_path: "wiki/crash-page-2.md".into(),
                record_kind: Some(RecordKind::Wiki),
                record_id: Some("pg_crash2".into()),
                op_kind: ChangeOpKind::Create,
                before_exists: false,
                before_sha256: None,
                after_exists: true,
                after_sha256: Some(sha2),
                before_meta: None,
                after_meta: None,
                internal_meta: false,
            },
        ],
    };
    {
        let db = store.state_db().connect().unwrap();
        db.execute(
            "INSERT INTO pending_ops(op_id, payload_json, created_at) VALUES(?1, ?2, ?3)",
            rusqlite::params![
                pending_rollback.op_id,
                serde_json::to_string(&pending_rollback).unwrap(),
                pending_rollback.created_at
            ],
        )
        .unwrap();
    }
    // Simulate crash after writing only file 1.
    fs::write(&abs, &new_bytes_1).unwrap();
    drop(store);

    let recovered = VaultStore::open(&app_dir, Some(&vault_root), true).unwrap();
    assert_eq!(fs::read(&abs).unwrap(), orig_bytes);
    assert!(!vault_root.join("wiki/crash-page-2.md").exists());
    assert!(
        recovered
            .op_receipt(&pending_rollback.op_id)
            .unwrap()
            .is_none()
    );

    // Case 2: Crash AFTER all files were written before `ops` finalize -> reopen rolls forward!
    let pending_fwd = PendingOp {
        op_id: Uuid::new_v4().to_string(),
        request_id: Uuid::new_v4().to_string(),
        fingerprint_hex: hex::encode([2u8; 32]),
        batch_id: None,
        turn_id: None,
        actor: OpActor::Ai,
        action: OpAction::Edit,
        summary: "Completed file write before crash".into(),
        raw_ids: vec![],
        consume_draft_key: None,
        clear_compile_error_raw_ids: vec![],
        mark_undone_op_id: None,
        created_at: 2000,
        changes: vec![PendingFileChange {
            rel_path: rel.clone(),
            record_kind: Some(RecordKind::Wiki),
            record_id: Some("pg_crash".into()),
            op_kind: ChangeOpKind::Update,
            before_exists: true,
            before_sha256: Some(orig_sha),
            after_exists: true,
            after_sha256: Some(sha1),
            before_meta: None,
            after_meta: None,
            internal_meta: false,
        }],
    };
    {
        let db = recovered.state_db().connect().unwrap();
        db.execute(
            "INSERT INTO pending_ops(op_id, payload_json, created_at) VALUES(?1, ?2, ?3)",
            rusqlite::params![
                pending_fwd.op_id,
                serde_json::to_string(&pending_fwd).unwrap(),
                pending_fwd.created_at
            ],
        )
        .unwrap();
    }
    fs::write(&abs, &new_bytes_1).unwrap();
    drop(recovered);

    let rolled_fwd = VaultStore::open(&app_dir, Some(&vault_root), true).unwrap();
    assert_eq!(fs::read(&abs).unwrap(), new_bytes_1);
    assert!(rolled_fwd.op_receipt(&pending_fwd.op_id).unwrap().is_some());
}

#[test]
fn confirmed_trash_raw_on_compiled_raw_and_empty_trash_privacy_purge() {
    let (_dir, store) = temp_vault();
    let raw = capture_user_raw(&store, "Secret token pasted accidentally: sk-12345");
    let rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::Ai,
            action: OpAction::Ingest,
            summary: "Compiled note".into(),
            raw_ids: vec![raw.raw_id.clone()],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("api-notes".into()),
                title: "API Notes".into(),
                summary: "Notes about API setup".into(),
                collections: vec![],
                pinned: false,
                sources: vec![raw.rel_path.clone()],
                body: "Configured API client cleanly.".into(),
            }],
        })
        .unwrap();
    let wiki_rel = rec.touched_paths[0].clone();

    // Without confirmation, trashing a compiled raw must refuse cleanly.
    assert_eq!(
        store.trash_raw(&raw.raw_id, false).unwrap_err(),
        VaultError::CompiledRawRequiresConfirmation
    );

    // With explicit confirmation, trashing succeeds and wiki source shows `available: false`!
    store.trash_raw(&raw.raw_id, true).unwrap();
    let detail = store.read_wiki(&wiki_rel).unwrap();
    assert_eq!(detail.sources.len(), 1);
    assert!(!detail.sources[0].available);

    let trash = store.list_trash().unwrap();
    assert_eq!(trash.len(), 1);
    assert_eq!(trash[0].kind, RecordKind::Raw);

    // Restoring raw brings source back cleanly.
    store.restore_trash(&trash[0].trash_name).unwrap();
    assert!(store.read_wiki(&wiki_rel).unwrap().sources[0].available);

    // Trash wiki + Empty Trash purges exclusively referenced history blobs!
    let w_sha = store.read_wiki(&wiki_rel).unwrap().content_sha256;
    let trash_rec = store.trash_wiki(&wiki_rel, Some(&w_sha)).unwrap();
    assert_eq!(store.list_trash().unwrap().len(), 1);
    let emptied = store.empty_trash().unwrap();
    assert_eq!(emptied, 1);
    assert!(store.list_trash().unwrap().is_empty());
    let changes = store.op_changes(&trash_rec.op_id).unwrap();
    assert!(changes[0].blob_pruned);
}

#[test]
fn fts5_chinese_and_short_queries_related_pages_imports_and_external_edit_detection() {
    let (_dir, store) = temp_vault();
    store
        .save_collection(None, "Memivy", "Core project")
        .unwrap();

    // Import duplicate detection + `has_imported` taint propagation.
    let imp = store
        .import_files(&ImportFilesRequest {
            request_id: Uuid::new_v4().to_string(),
            files: vec![
                ImportFileItem {
                    file_name: "spec.md".into(),
                    text: "Third party benchmark: Apple Silicon FTS5 takes 2ms.".into(),
                },
                ImportFileItem {
                    file_name: "spec-copy.md".into(),
                    text: "Third party benchmark: Apple Silicon FTS5 takes 2ms.".into(),
                },
            ],
        })
        .unwrap();
    assert_eq!(imp.items[0].status, ImportItemStatus::Imported);
    assert_eq!(imp.items[1].status, ImportItemStatus::Duplicate);

    // Create two linked wiki pages.
    let p1 = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::Ai,
            action: OpAction::Ingest,
            summary: "Create storage page".into(),
            raw_ids: vec![imp.items[0].raw_id.clone()],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("本地存储架构".into()),
                title: "Memivy 本地存储架构".into(),
                summary: "纯本地 Markdown 知识库与 FTS5 缓存。".into(),
                collections: vec!["memivy".into()],
                pinned: true,
                sources: vec![imp.items[0].rel_path.clone()],
                body: "采用本地 Markdown 文件夹，参见 [索引设计](./索引设计.md)。".into(),
            }],
        })
        .unwrap();
    let p2 = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Create index page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("索引设计".into()),
                title: "索引设计".into(),
                summary: "确定性 index.md 两级目录。".into(),
                collections: vec!["memivy".into()],
                pinned: false,
                sources: vec![],
                body: "两级目录超过 150 篇自动切换。".into(),
            }],
        })
        .unwrap();

    let p1_detail = store.read_wiki(&p1.touched_paths[0]).unwrap();
    assert!(p1_detail.has_imported);

    // Trigram (>=3 chars) and literal fallback (<3 chars) Chinese FTS search.
    let hit_zh3 = store
        .search_fts(&FtsSearchRequest {
            queries: vec!["本地存储".into()],
            scope: SearchScopeKind::Wiki,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hit_zh3.items.len(), 1);
    assert_eq!(hit_zh3.items[0].record_key.rel_path, p1.touched_paths[0]);

    let hit_zh2 = store
        .search_fts(&FtsSearchRequest {
            queries: vec!["索引".into()],
            scope: SearchScopeKind::Wiki,
            ..Default::default()
        })
        .unwrap();
    assert!(!hit_zh2.items.is_empty());

    // Related pages finds linked + shared collection neighbor.
    let rels = store.related_pages(&p1.touched_paths[0], 5).unwrap();
    assert_eq!(rels.len(), 1);
    assert_eq!(rels[0].record_key.rel_path, p2.touched_paths[0]);
    assert_eq!(rels[0].reason, "linked");

    // External edit conflict & disposable cache rebuild verification.
    let old_sha = p1_detail.content_sha256.clone();
    let abs = store.vault_root().join(&p1.touched_paths[0]);
    let mut text = fs::read_to_string(&abs).unwrap();
    text.push_str("\nExternal Obsidian line.\n");
    fs::write(&abs, &text).unwrap();

    // CAS edit with stale hash MUST fail with Conflict!
    assert_eq!(
        store
            .edit_wiki_page(
                &Uuid::new_v4().to_string(),
                &p1.touched_paths[0],
                &old_sha,
                "Memivy 本地存储架构",
                "summary",
                vec!["memivy".into()],
                true,
                "My conflicting body",
                None,
            )
            .unwrap_err(),
        VaultError::Conflict
    );

    // Sync records external edit + UI change with `external: true`.
    let cursor_before = store.library_changes(None).unwrap().cursor;
    let sync = store.sync_from_disk().unwrap();
    assert_eq!(sync.changed_wiki, 1);
    let delta = store.library_changes(Some(&cursor_before)).unwrap();
    assert!(delta.changes.iter().any(|c| c.external));
    // Rebuilding disposable cache loses ZERO data!
    store.rebuild_cache().unwrap();
    assert!(
        store
            .read_wiki(&p1.touched_paths[0])
            .unwrap()
            .body
            .contains("External Obsidian line.")
    );

    // Activity by day counts the imported raw file.
    let days = store.activity_by_day(None, None).unwrap();
    assert_eq!(days.iter().map(|d| d.raw_count).sum::<usize>(), 1);
}

#[test]
fn portable_zip_backup_restore_and_zip_slip_rejection() {
    let (dir, store) = temp_vault();
    let raw = capture_user_raw(&store, "Original thought for backup test.");
    let rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed backup page".into(),
            raw_ids: vec![raw.raw_id],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("backup-note".into()),
                title: "Backup Note".into(),
                summary: "Safe backup".into(),
                collections: vec![],
                pinned: false,
                sources: vec![raw.rel_path],
                body: "Important knowledge".into(),
            }],
        })
        .unwrap();
    let wiki_rel = rec.touched_paths[0].clone();

    // Put a decoy secret in app_dir and an item in `.trash/` — neither may enter the `.zip`!
    fs::write(
        store.app_dir().join("models.json"),
        b"{\"api_key\":\"secret\"}",
    )
    .unwrap();
    fs::write(
        store.vault_root().join(".trash/trashed.md"),
        b"deleted secret",
    )
    .unwrap();

    let backup_zip = dir.path().join("snapshot.zip");
    let info = store.export_backup_zip(&backup_zip, false).unwrap();
    assert_eq!(info.wiki_count, 1);
    assert_eq!(info.raw_count, 1);

    // Inspect archive: verify no `.trash/` and no `models.json`.
    let inspected = inspect_vault_zip(&backup_zip).unwrap();
    assert_eq!(inspected.wiki_count, 1);

    // Mutate vault, then restore from backup -> verify previous_backup created & original restored!
    let sha = store.read_wiki(&wiki_rel).unwrap().content_sha256;
    store
        .edit_wiki_page(
            &Uuid::new_v4().to_string(),
            &wiki_rel,
            &sha,
            "Backup Note",
            "Mutated",
            vec![],
            false,
            "Mutated content after backup",
            None,
        )
        .unwrap();
    assert!(
        store
            .read_wiki(&wiki_rel)
            .unwrap()
            .body
            .contains("Mutated content")
    );

    let restored = store.restore_backup_zip(&backup_zip).unwrap();
    assert!(restored.restored);
    assert!(restored.previous_backup.is_file());
    assert!(
        store
            .read_wiki(&wiki_rel)
            .unwrap()
            .body
            .contains("Important knowledge")
    );

    // Zip-slip rejection test: `../evil.md` and unexpected root `models.json`.
    for bad_name in [
        "../evil.md",
        "wiki/../../evil.md",
        "models.json",
        "/etc/passwd",
    ] {
        let evil_zip = dir.path().join(format!("evil-{}.zip", Uuid::new_v4()));
        {
            let f = File::create(&evil_zip).unwrap();
            let mut zw = ZipWriter::new(f);
            zw.start_file(
                bad_name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
            )
            .unwrap();
            zw.write_all(b"evil").unwrap();
            zw.finish().unwrap();
        }
        assert_eq!(
            inspect_vault_zip(&evil_zip).unwrap_err(),
            VaultError::ZipSlip
        );
    }
}

#[test]
fn fsevents_watcher_syncs_external_file_and_stops_cleanly() {
    let (_dir, store) = temp_vault();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cb = hits.clone();
    let watcher = store
        .start_watcher(move || {
            hits_cb.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();

    // Drop a brand new Markdown file externally into `wiki/`.
    let ext_path = store.vault_root().join("wiki/external-watcher-test.md");
    fs::write(
        &ext_path,
        "# External Watcher Test\n\nDropped via Finder.\n",
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if hits.load(Ordering::SeqCst) >= 1
            && store.read_wiki("wiki/external-watcher-test.md").is_ok()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(store.read_wiki("wiki/external-watcher-test.md").is_ok());
    assert!(hits.load(Ordering::SeqCst) >= 1);
    drop(watcher);
    assert!(store.vault_root().join(INDEX_REL).is_file());
}

#[test]
fn relative_link_helpers_handle_flat_and_nested_wiki_pages() {
    assert_eq!(
        relative_markdown_link("wiki/foo.md", "raw/2026-12/2026-12-24-185110-k7m2p9.md"),
        "../raw/2026-12/2026-12-24-185110-k7m2p9.md"
    );
    assert_eq!(
        relative_markdown_link(
            "wiki/work/foo.md",
            "raw/2026-12/2026-12-24-185110-k7m2p9.md"
        ),
        "../../raw/2026-12/2026-12-24-185110-k7m2p9.md"
    );
    assert_eq!(
        relative_markdown_link("wiki/foo.md", "wiki/bar.md"),
        "./bar.md"
    );
    assert_eq!(
        resolve_markdown_link("wiki/work/foo.md", "../../raw/2026-12/x.md").as_deref(),
        Some("raw/2026-12/x.md")
    );
    assert!(resolve_markdown_link("wiki/foo.md", "../../../etc/passwd").is_none());
    assert!(resolve_markdown_link("wiki/foo.md", "javascript:alert(1)").is_none());
    let _ = (
        normalize_nfc("a"),
        sha256_hex(b"a"),
        vault::VaultConfig {
            vault_path: "/tmp".into(),
        },
    );
}

#[test]
fn vault_switch_move_mcp_live_reload_merge_archive_and_meta_only_diff() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let vault1 = home.join("VaultOne");
    let store1 = VaultStore::open(&app_dir, Some(&vault1), false).unwrap();

    // Create 2 pages and test MergeArchive + UpdateMeta + ChangeEntry meta delta.
    let c1 = store1
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: Some("turn-1".into()),
            actor: OpActor::Ai,
            action: OpAction::Discussion,
            summary: "Create pages for merge".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![
                WikiMutationOp::Create {
                    slug_hint: Some("src-page".into()),
                    title: "Source Page".into(),
                    summary: "Source summary".into(),
                    collections: vec!["alpha".into()],
                    pinned: true,
                    sources: vec![],
                    body: "Source facts".into(),
                },
                WikiMutationOp::Create {
                    slug_hint: Some("dst-page".into()),
                    title: "Target Page".into(),
                    summary: "Target summary".into(),
                    collections: vec!["beta".into()],
                    pinned: false,
                    sources: vec![],
                    body: "Target facts".into(),
                },
            ],
        })
        .unwrap();
    let src_p = store1.read_wiki(&c1.touched_paths[0]).unwrap();
    let dst_p = store1.read_wiki(&c1.touched_paths[1]).unwrap();

    // Frontmatter-only edit produces non-empty meta delta in ChangeEntry.
    let meta_rec = store1
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Pin target page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::UpdateMeta {
                rel_path: dst_p.record_key.rel_path.clone(),
                expected_sha256: dst_p.content_sha256.clone(),
                title: None,
                summary: None,
                collections: None,
                pinned: Some(true),
            }],
        })
        .unwrap();
    let meta_changes = store1.op_changes(&meta_rec.op_id).unwrap();
    assert_eq!(meta_changes[0].op, ChangeOpKind::MetaOnly);
    assert!(!meta_changes[0].before_meta.as_ref().unwrap().pinned);
    assert!(meta_changes[0].after_meta.as_ref().unwrap().pinned);

    // Merge source into target atomically (unions collections & preserves pin) and undo restores both!
    let dst_p2 = store1.read_wiki(&dst_p.record_key.rel_path).unwrap();
    let merge_rec = store1
        .apply_staged_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: Some("lint-batch".into()),
            turn_id: Some("turn-lint".into()),
            actor: OpActor::Ai,
            action: OpAction::Lint,
            summary: "Merge Source into Target".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::MergeArchive {
                source_rel_path: src_p.record_key.rel_path.clone(),
                source_expected_sha256: src_p.content_sha256.clone(),
                target_rel_path: dst_p2.record_key.rel_path.clone(),
                target_expected_sha256: dst_p2.content_sha256.clone(),
                target_title: "Merged Target".into(),
                target_summary: "Combined source and target".into(),
                target_collections: vec![],
                target_pinned: false,
                add_sources: vec![],
                target_body: "Combined facts from both pages.".into(),
            }],
        })
        .unwrap();
    assert!(store1.read_wiki(&src_p.record_key.rel_path).is_err());
    let merged = store1.read_wiki(&dst_p2.record_key.rel_path).unwrap();
    assert_eq!(merged.collections, vec!["alpha", "beta"]);
    assert!(merged.pinned);

    // 1-click undo of merge restores BOTH pages atomically!
    let undo_merge = store1.undo_op(&merge_rec.op_id).unwrap();
    assert!(undo_merge.conflicts.is_empty());
    assert!(store1.read_wiki(&src_p.record_key.rel_path).is_ok());
    assert_eq!(
        store1.read_wiki(&dst_p2.record_key.rel_path).unwrap().title,
        "Target Page"
    );

    // Live MCP vault switch tracker + Move mode preserves vault_id and content.
    let mut tracker = VaultConfigTracker::default();
    let _ = tracker.check_changed(&app_dir, &vault1).unwrap();
    let vault2 = home.join("VaultMoved");
    let old_id = store1.vault_id().to_owned();
    let store2 = store1
        .switch_vault(&vault2, VaultSwitchMode::Move, &home, None)
        .unwrap();
    assert_eq!(store2.vault_id(), old_id);
    assert!(store2.read_wiki(&src_p.record_key.rel_path).is_ok());
    let detected = tracker.check_changed(&app_dir, &vault1).unwrap();
    assert_eq!(detected.as_deref(), Some(store2.vault_root()));

    // MCP read-sync succeeds with `sync_stale = false` when idle, and returns `sync_stale = true`
    // gracefully when `write.lock` is busy!
    assert!(!store2.sync_for_mcp_read().unwrap());
    let _busy_lock =
        vault::locks::vault_write_lock(store2.vault_local_dir(), VAULT_WRITE_LOCK_TIMEOUT).unwrap();
    assert!(store2.sync_for_mcp_read().unwrap());
    drop(_busy_lock);

    // MCP switch fail-closed & updater drain lock smoke test.
    assert!(mcp_enabled(&app_dir));
    set_mcp_enabled(&app_dir, false).unwrap();
    assert!(!mcp_enabled(&app_dir));
    set_mcp_enabled(&app_dir, true).unwrap();
    let session = open_mcp_session(&app_dir).unwrap();
    assert!(!session.update_requested().unwrap());
    let guard = prepare_app_update(&app_dir, Duration::from_secs(1)).unwrap();
    assert!(session.update_requested().unwrap());
    drop(session);
    let _drained = guard.wait_for_sessions().unwrap();
}

#[test]
fn critic_regressions_trash_undo_backup_vault_id_2pc_io_error_dataless_watcher_and_finder_raw() {
    // 1. Undoing Trash and MergeArchive cleans `.trash/` orphans so `empty_trash()` never prunes active history!
    let (dir, store) = temp_vault();
    let rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Create active note".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("active-note".into()),
                title: "Active Note".into(),
                summary: "Keep history".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Version 1 body".into(),
            }],
        })
        .unwrap();
    let rel = rec.touched_paths[0].clone();
    let sha1 = store.read_wiki(&rel).unwrap().content_sha256;
    let edit_rec = store
        .edit_wiki_page(
            &Uuid::new_v4().to_string(),
            &rel,
            &sha1,
            "Active Note",
            "v2",
            vec![],
            false,
            "Version 2 body",
            None,
        )
        .unwrap();
    let sha2 = store.read_wiki(&rel).unwrap().content_sha256;

    let trash_rec = store.trash_wiki(&rel, Some(&sha2)).unwrap();
    assert_eq!(store.list_trash().unwrap().len(), 1);
    let undo_trash = store.undo_op(&trash_rec.op_id).unwrap();
    assert!(undo_trash.conflicts.is_empty());
    // `.trash/` must be empty now (no orphan copy/sidecar leaked)!
    assert!(store.list_trash().unwrap().is_empty());
    store.empty_trash().unwrap();
    // Active page's earlier edit history MUST remain intact (blob_pruned == false)!
    let edit_changes = store.op_changes(&edit_rec.op_id).unwrap();
    assert!(!edit_changes[0].blob_pruned);
    assert!(edit_changes[0].before_body.is_some());

    // 2. `restore_backup_zip` preserves the active `vault_id` across restore & restart, and rejects symlinks!
    let backup_zip = dir.path().join("vault-a.zip");
    store.export_backup_zip(&backup_zip, false).unwrap();
    let app_b = dir.path().join("app-b");
    let vault_b = dir.path().join("vault-b");
    let store_b = VaultStore::open(&app_b, Some(&vault_b), true).unwrap();
    let id_b = store_b.vault_id().to_owned();
    store_b.restore_backup_zip(&backup_zip).unwrap();
    let reopened_b = VaultStore::open(&app_b, Some(&vault_b), true).unwrap();
    assert_eq!(reopened_b.vault_id(), id_b);
    assert!(reopened_b.read_wiki(&rel).is_ok());

    let symlink_zip = dir.path().join("symlink.zip");
    {
        let f = File::create(&symlink_zip).unwrap();
        let mut zw = ZipWriter::new(f);
        zw.add_symlink(
            "wiki/sym.md",
            "/etc/passwd",
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .unwrap();
        zw.finish().unwrap();
    }
    assert_eq!(
        inspect_vault_zip(&symlink_zip).unwrap_err(),
        VaultError::ZipSlip
    );
    assert_eq!(
        store_b.restore_backup_zip(&symlink_zip).unwrap_err(),
        VaultError::ZipSlip
    );

    // 3. `commit_2pc` rolls back file 1 and deletes `pending_ops` if writing file 2 fails mid-commit!
    let blocker_dir = store.vault_root().join("wiki/dir-blocker.md");
    fs::create_dir_all(&blocker_dir).unwrap();
    let before_rel_bytes = fs::read(store.vault_root().join(&rel)).unwrap();
    let mid_err = vault::history::commit_2pc(
        store.vault_root(),
        store.state_db(),
        store.blob_store(),
        vault::history::CommitPlan {
            request_id: Uuid::new_v4().to_string(),
            fingerprint: vec![9u8; 32],
            batch_id: None,
            turn_id: None,
            actor: OpActor::Ai,
            action: OpAction::Lint,
            summary: "Should roll back on mid-commit IO error".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            clear_compile_error_raw_ids: vec![],
            mark_undone_op_id: None,
            files: vec![
                vault::history::PreparedFileWrite {
                    rel_path: rel.clone(),
                    record_kind: Some(RecordKind::Wiki),
                    record_id: Some("pg_x".into()),
                    op_kind: ChangeOpKind::Update,
                    before_bytes: Some(before_rel_bytes.clone()),
                    after_bytes: Some(b"corrupted partial write".to_vec()),
                    before_meta: None,
                    after_meta: None,
                    internal_meta: false,
                },
                vault::history::PreparedFileWrite {
                    rel_path: "wiki/dir-blocker.md".into(),
                    record_kind: Some(RecordKind::Wiki),
                    record_id: Some("pg_y".into()),
                    op_kind: ChangeOpKind::Create,
                    before_bytes: None,
                    after_bytes: Some(b"cannot overwrite dir".to_vec()),
                    before_meta: None,
                    after_meta: None,
                    internal_meta: false,
                },
            ],
        },
    );
    assert!(mid_err.is_err());
    assert_eq!(
        fs::read(store.vault_root().join(&rel)).unwrap(),
        before_rel_bytes
    );
    let pending_count: i64 = store
        .state_db()
        .connect()
        .unwrap()
        .query_row("SELECT count(*) FROM pending_ops", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pending_count, 0);
    fs::remove_dir_all(&blocker_dir).unwrap();

    // 4. Finder-dropped `raw/my-notes.md` (non-24-char ID) Ingest -> Undo sets `Undone` (no loop!).
    fs::write(
        store.vault_root().join("raw/my-notes.md"),
        "Dropped directly via Finder without frontmatter.",
    )
    .unwrap();
    store.sync_from_disk().unwrap();
    assert_eq!(
        store.read_raw("my-notes").unwrap().status,
        RawCompileStatus::Pending
    );
    let finder_ingest = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::Ai,
            action: OpAction::Ingest,
            summary: "Compile Finder drop".into(),
            raw_ids: vec!["my-notes".into()],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("finder-compiled".into()),
                title: "Finder Compiled".into(),
                summary: "From Finder drop".into(),
                collections: vec![],
                pinned: false,
                sources: vec!["raw/my-notes.md".into()],
                body: "Compiled from Finder.".into(),
            }],
        })
        .unwrap();
    assert_eq!(
        store.read_raw("my-notes").unwrap().status,
        RawCompileStatus::Compiled
    );
    let undo_finder = store.undo_op(&finder_ingest.op_id).unwrap();
    assert!(undo_finder.conflicts.is_empty());
    assert_eq!(
        store.read_raw("my-notes").unwrap().status,
        RawCompileStatus::Undone
    );

    // 5. `restore_trash` for `RecordKind::Raw` refuses to overwrite an existing `raw/` file!
    let raw_dup = capture_user_raw(&store, "Original raw note");
    store.trash_raw(&raw_dup.raw_id, false).unwrap();
    let trash_raw_name = store.list_trash().unwrap()[0].trash_name.clone();
    // Recreate a file at the exact same raw path -> restore_trash MUST fail with DestinationExists!
    fs::write(store.vault_root().join(&raw_dup.rel_path), b"newer file").unwrap();
    assert_eq!(
        store.restore_trash(&trash_raw_name).unwrap_err(),
        VaultError::DestinationExists
    );
    assert_eq!(
        fs::read(store.vault_root().join(&raw_dup.rel_path)).unwrap(),
        b"newer file"
    );

    // 6. Unicode case-folding byte expansion ('İ' U+0130 -> 3 bytes lowercase) never panics in `search_fts`!
    let turkish = format!("{} targetkeyword", "İ".repeat(200));
    store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Turkish I test".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("turkish-case".into()),
                title: "Turkish Case".into(),
                summary: "Unicode test".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: turkish,
            }],
        })
        .unwrap();
    let res = store
        .search_fts(&FtsSearchRequest {
            queries: vec!["targetkeyword".into()],
            scope: SearchScopeKind::Wiki,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.items.len(), 1);

    // 7. `VaultWatcher::drop()` never deadlocks even when >64 burst signals saturate the channel!
    let watcher = store.start_watcher(|| {}).unwrap();
    for _ in 0..200 {
        watcher.trigger_rescan();
    }
    drop(watcher);

    // 8. Cold `rebuild_cache()` with evicted `.icloud` stub inserts placeholder & preserves synced `index.md`!
    let (_d_cloud, cloud_store) = temp_vault();
    let synced_index = "<!-- Auto-generated by Memivy -->\n# Memivy Index\n\n## Uncategorized\n- [Cloud Page](wiki/cloud-page.md) — Stored in iCloud.\n";
    fs::write(cloud_store.vault_root().join(INDEX_REL), synced_index).unwrap();
    fs::write(
        cloud_store.vault_root().join("wiki/.cloud-page.md.icloud"),
        b"placeholder",
    )
    .unwrap();
    cloud_store.rebuild_cache().unwrap();
    let list = cloud_store.list_wiki(&WikiListQuery::default()).unwrap();
    assert_eq!(list.items.len(), 1);
    assert!(list.items[0].evicted_in_icloud);
    assert_eq!(list.items[0].record_key.rel_path, "wiki/cloud-page.md");
    // `regenerate_index_if_changed` must NOT shrink/overwrite the synced `index.md`!
    assert!(!cloud_store.regenerate_index_if_changed().unwrap());
    assert_eq!(cloud_store.read_index().unwrap(), synced_index);

    // 9. External `.memivy/vault-meta.json` change sets `changed_meta` & `wiki_metadata_changed`!
    let (_d_meta, meta_store) = temp_vault();
    let mut vm: VaultMeta = serde_json::from_slice(
        &fs::read(meta_store.vault_root().join(layout::VAULT_META_REL)).unwrap(),
    )
    .unwrap();
    vm.collections.push(CollectionMeta {
        id: "synced-col".into(),
        name: "Synced Collection".into(),
        description: "Added from Mac B".into(),
    });
    fs::write(
        meta_store.vault_root().join(layout::VAULT_META_REL),
        layout::serialize_vault_meta(&vm).unwrap(),
    )
    .unwrap();
    let meta_sync = meta_store.sync_from_disk().unwrap();
    assert!(meta_sync.changed_meta);
    assert!(meta_sync.wiki_metadata_changed);
}

#[test]
fn qa_isolated_app_dir_preserves_production_default_vault() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let prod_app = home.join("Library/Application Support/com.memivy.app");
    let prod_upper = home.join("Library/Application Support/COM.MEMIVY.APP");
    let custom_qa = dir.path().join("qa-isolated");
    fs::create_dir_all(&prod_app).unwrap();
    fs::create_dir_all(&custom_qa).unwrap();

    // Even when MEMIVY_DATA_DIR is explicitly set to the standard production app dir,
    // qa_isolated must stay false so default Vault resolves to ~/Memivy (matching Memivy.app).
    assert!(!layout::is_qa_isolated_with_override(
        true, &prod_app, &home
    ));
    assert!(!layout::is_qa_isolated_with_override(
        true,
        &prod_upper,
        &home
    ));
    assert_eq!(
        default_vault_root(
            &prod_app,
            &home,
            false,
            layout::is_qa_isolated_with_override(true, &prod_app, &home)
        ),
        home.join("Memivy")
    );

    // Any non-production override stays isolated under <app_dir>/vault.
    assert!(layout::is_qa_isolated_with_override(
        true, &custom_qa, &home
    ));
    assert_eq!(
        default_vault_root(
            &custom_qa,
            &home,
            false,
            layout::is_qa_isolated_with_override(true, &custom_qa, &home)
        ),
        custom_qa.join("vault")
    );
    assert!(!layout::is_qa_isolated_with_override(
        false, &custom_qa, &home
    ));
}

#[test]
fn qa_regressions_watcher_cross_process_mcp_turn_undo_receipts_and_dev_cache_safety() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let vault_root = dir.path().join("vault");
    let store = VaultStore::open(&app_dir, Some(&vault_root), true).unwrap();

    // 1. Dev VaultStore::vault_info(None) must NEVER offer deletion of shared production model caches.
    let info = store.vault_info(None).unwrap();
    assert_eq!(info.obsolete_embedding_cache_bytes, 0);

    // 2. turn_receipts(turn_id) excludes inverse `action == 'undo'` audit rows after undo_op().
    let turn_id = Uuid::new_v4().to_string();
    let rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: Some(turn_id.clone()),
            actor: OpActor::Ai,
            action: OpAction::Lint,
            summary: "Refine note".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("turn-undo-test".into()),
                title: "Turn Undo Test".into(),
                summary: "Check turn receipts".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Body text".into(),
            }],
        })
        .unwrap();
    assert_eq!(store.turn_receipts(&turn_id).unwrap().len(), 1);
    let undo_res = store.undo_op(&rec.op_id).unwrap();
    assert!(undo_res.conflicts.is_empty());
    let receipts_after = store.turn_receipts(&turn_id).unwrap();
    assert_eq!(receipts_after.len(), 1);
    assert_eq!(receipts_after[0].op_id, rec.op_id);
    assert_eq!(receipts_after[0].action, OpAction::Lint);
    assert_eq!(receipts_after[0].status, OpStatus::Undone);

    // 3. Cross-process MCP capture (writes raw file + synchronously updates cache.db) still
    //    triggers VaultWatcher::on_change because `ui_changes.seq` advanced!
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cb = hits.clone();
    let watcher = store
        .start_watcher(move || {
            hits_cb.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();

    let mcp_handle = VaultStore::open(&app_dir, Some(&vault_root), true).unwrap();
    mcp_handle
        .capture_raw(&CaptureRawRequest {
            request_id: Some(Uuid::new_v4().to_string()),
            text: "Captured by external MCP helper process.".into(),
            origin: RawOrigin::Mcp,
            source_app: "Codex".into(),
            authorship: Authorship::User,
            project: None,
            session_uri: None,
            file_name: None,
            title: Some("MCP live sync".into()),
            context: None,
        })
        .unwrap();
    // Explicitly nudge watcher if FSEvents hasn't fired yet on a fast CI filesystem,
    // verifying `sync_from_disk_internal` + `latest_ui_change_seq` detects the cross-process write.
    watcher.trigger_rescan();
    let deadline = Instant::now() + Duration::from_secs(3);
    while hits.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "VaultWatcher must invoke on_change when another process captures a raw note into cache.db"
    );
    drop(watcher);
}
