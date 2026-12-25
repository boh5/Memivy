//! Read-only lossless one-time migrator from legacy Memivy v0.1.2–v0.1.14 (`memivy.db`,
//! SQLite Schema 1–3) to the clean-sheet LLM Wiki Vault.
//!
//! Guarantees:
//! - Zero LLM calls (instant, offline, $0 API cost).
//! - Opens `memivy.db` strictly `SQLITE_OPEN_READ_ONLY` — never mutates source DB.
//! - Stages entire new Vault in a temp dir first, verifies integrity, atomically publishes,
//!   and archives original `memivy.db` into `<app_dir>/legacy/memivy-v0.1.14-backup-<ts>.db`.
//! - Preserves captures -> `raw/`, active memories -> `wiki/`, collections -> `vault-meta.json`,
//!   pins, historical `memory_versions` -> `history/objects/` + `state.db.ops`, trash -> `.trash/`,
//!   and conversations/citations/drafts -> `state.db`.
use super::{
    backup::move_dir_cross_fs,
    cache::CacheDb,
    frontmatter,
    history::BlobStore,
    index_gen,
    layout::{self, VAULT_META_REL, VaultConfig},
    state_db::{StateDb, now_ms},
    types::*,
};
use crate::{
    fs_util::{
        ensure_private_dir, norm_path_key, sha256_bytes, sha256_hex, write_atomic,
        write_json_pretty,
    },
    model_cache,
};
use chrono::{Local, TimeZone};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};
use uuid::Uuid;

const LEGACY_APPLICATION_ID: i64 = 0x4d454d59; // MEMY
const LEGACY_MAX_SCHEMA: i64 = 3;

/// Inspect `<app_dir>` to determine whether a legacy v0.1.2–v0.1.14 `memivy.db` exists.
pub fn detect_legacy_db(app_dir: &Path, model_cache_dir: Option<&Path>) -> LegacyDbDetection {
    detect_legacy_db_with_cache(app_dir, model_cache_dir, true)
}

/// Inspect `<app_dir>` for legacy `memivy.db`, optionally skipping the shared global model cache
/// scan (used by `Memivy Dev` / isolated QA so Dev never touches production model caches).
pub fn detect_legacy_db_with_cache(
    app_dir: &Path,
    model_cache_dir: Option<&Path>,
    check_shared_model_cache: bool,
) -> LegacyDbDetection {
    let obsolete_embedding_cache_bytes = if let Some(dir) = model_cache_dir {
        model_cache::obsolete_embedding_cache_bytes(dir)
    } else if check_shared_model_cache {
        model_cache::model_cache_root()
            .map(|r| model_cache::obsolete_embedding_cache_bytes(&r))
            .unwrap_or(0)
    } else {
        0
    };

    let db_path = app_dir.join("memivy.db");
    if db_path.is_file()
        && let Ok(conn) = open_legacy_readonly(&db_path)
    {
        let memories: i64 = conn
            .query_row(
                "SELECT count(*) FROM memories WHERE state='active'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let captures: i64 = conn
            .query_row(
                "SELECT count(*) FROM captures c JOIN capture_state s ON s.capture_id=c.id WHERE s.availability='active' AND c.text IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        return LegacyDbDetection {
            status: "ready_to_migrate".into(),
            counts: Some(LegacyCounts {
                memories: memories.max(0) as usize,
                captures: captures.max(0) as usize,
            }),
            obsolete_embedding_cache_bytes,
        };
    }

    let legacy_dir = app_dir.join("legacy");
    let has_archived = fs::read_dir(&legacy_dir).ok().is_some_and(|mut it| {
        it.any(|e| {
            e.ok().is_some_and(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("memivy-") && n.ends_with(".db"))
            })
        })
    });

    LegacyDbDetection {
        status: if has_archived { "migrated" } else { "none" }.into(),
        counts: None,
        obsolete_embedding_cache_bytes,
    }
}

fn open_legacy_readonly(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let app: i64 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let ver: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if app != LEGACY_APPLICATION_ID || !(1..=LEGACY_MAX_SCHEMA).contains(&ver) {
        return Err(VaultError::Schema);
    }
    Ok(conn)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LegacyOrigin {
    Imported {
        file_name: String,
    },
    User {
        app: String,
        project: Option<String>,
        uri: Option<String>,
    },
    Agent {
        app: String,
        project: Option<String>,
        uri: Option<String>,
    },
    Conversation {
        #[allow(dead_code)]
        conversation_id: String,
        #[allow(dead_code)]
        message_id: String,
        #[allow(dead_code)]
        message_role: String,
        #[allow(dead_code)]
        confirmed_by: String,
    },
    Discussion {
        #[allow(dead_code)]
        conversation_id: String,
        #[allow(dead_code)]
        message_id: String,
        app: String,
        project: Option<String>,
        uri: Option<String>,
    },
}

struct LegacyVersionRow {
    id: String,
    title: Option<String>,
    body: Option<String>,
    actor: String,
    created_at: i64,
}

/// Migrate `<app_dir>/memivy.db` losslessly into `target_vault_root`.
/// Archives original `memivy.db` into `<app_dir>/legacy/` and never deletes source data.
pub fn migrate_legacy_db(
    app_dir: &Path,
    target_vault_root: &Path,
    clean_embedding_cache: bool,
    model_cache_dir: Option<&Path>,
) -> Result<LegacyMigrationResult> {
    ensure_private_dir(app_dir)?;
    let legacy_db_path = app_dir.join("memivy.db");
    if !legacy_db_path.is_file() {
        return Err(VaultError::Unavailable);
    }
    let src = open_legacy_readonly(&legacy_db_path)?;

    // Validate target BEFORE doing migration work: accept missing dir, empty dir, OR a
    // freshly-initialized empty Memivy Vault (0 wiki, 0 raw, 0 trash — created on first launch!).
    if !layout::is_empty_or_fresh_empty_vault(target_vault_root)? {
        return Err(VaultError::DestinationExists);
    }
    // Reuse existing `vault_id` if a freshly-initialized empty Vault already exists at target
    // (so a running app stays bound cleanly to the same local `vaults/<vault_id>/` namespace).
    let existing_fresh_vault_id = fs::read(target_vault_root.join(VAULT_META_REL))
        .ok()
        .and_then(|b| serde_json::from_slice::<VaultMeta>(&b).ok())
        .map(|m| m.vault_id)
        .filter(|id| !id.trim().is_empty());

    let staging_parent = app_dir.join("staging");
    ensure_private_dir(&staging_parent)?;
    let staging_vault = tempfile::tempdir_in(&staging_parent)?;
    layout::ensure_vault_dirs(staging_vault.path())?;

    let vault_id = existing_fresh_vault_id.unwrap_or_else(|| Uuid::new_v4().to_string());

    // 1. Migrate active collections -> `.memivy/vault-meta.json`.
    let mut legacy_col_id_to_slug: HashMap<String, String> = HashMap::new();
    let mut used_col_slugs: HashSet<String> = HashSet::new();
    let mut collections_meta: Vec<CollectionMeta> = Vec::new();
    {
        let mut stmt = src.prepare(
            "SELECT id, name, description FROM collections WHERE archived=0 ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (col_id, name, description) = row?;
            let base = layout::slugify_collection_id(&name);
            let mut slug = base.clone();
            let mut n = 2usize;
            while used_col_slugs.contains(&slug) {
                slug = format!("{base}-{n}");
                n += 1;
            }
            used_col_slugs.insert(slug.clone());
            legacy_col_id_to_slug.insert(col_id, slug.clone());
            collections_meta.push(CollectionMeta {
                id: slug,
                name,
                description,
            });
        }
    }
    let vault_meta = VaultMeta {
        schema: 1,
        vault_id: vault_id.clone(),
        collections: collections_meta.clone(),
    };
    write_json_pretty(
        &staging_vault.path().join(VAULT_META_REL),
        &vault_meta,
        None,
    )?;

    // 2. Migrate captures (`active` -> `raw/YYYY-MM/`, `trashed` -> `.trash/`, `purged` -> skipped).
    let mut legacy_cap_to_raw_rel: HashMap<String, String> = HashMap::new();
    let mut legacy_cap_to_raw_id: HashMap<String, String> = HashMap::new();
    let mut imported_cap_ids: HashSet<String> = HashSet::new();
    let mut used_raw_ids: HashSet<String> = HashSet::new();
    let mut migrated_raw = 0usize;
    let mut migrated_trash = 0usize;

    {
        let mut stmt = src.prepare(
            "SELECT c.id, c.request_id, c.text, c.source, c.created_at, s.availability
             FROM captures c JOIN capture_state s ON s.capture_id = c.id
             ORDER BY c.created_at ASC, c.id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        for row in rows {
            let (cap_id, req_id, text_opt, source_opt, created_at_ms, avail) = row?;
            if avail == "purged" {
                continue;
            }
            let Some(text) = text_opt else {
                continue;
            };
            let dt = Local
                .timestamp_millis_opt(created_at_ms)
                .single()
                .unwrap_or_else(Local::now);
            let mut raw_id = layout::generate_raw_id(dt);
            while used_raw_ids.contains(&raw_id) {
                raw_id = layout::generate_raw_id(dt);
            }
            used_raw_ids.insert(raw_id.clone());
            let raw_rel = layout::raw_rel_path_from_id(&raw_id)?;

            let (origin, source_app, authorship, project, session_uri, file_name) =
                map_legacy_origin(source_opt.as_deref());
            if authorship == Authorship::ImportedUnknown {
                imported_cap_ids.insert(cap_id.clone());
            }

            let fm = RawFrontmatter {
                id: raw_id.clone(),
                request_id: Some(req_id),
                created_at: dt.to_rfc3339(),
                origin,
                source_app,
                authorship,
                project,
                session_uri,
                file_name,
                title: None,
                context: None,
                extra: vec![(
                    "legacy_capture_id".into(),
                    format!(
                        "legacy_capture_id: {}",
                        frontmatter::format_yaml_scalar(&cap_id)
                    ),
                )],
            };
            let serialized = frontmatter::serialize_raw_doc(&fm, &text);

            if avail == "active" {
                write_atomic(
                    &staging_vault.path().join(&raw_rel),
                    serialized.as_bytes(),
                    None,
                )?;
                legacy_cap_to_raw_rel.insert(cap_id.clone(), raw_rel);
                legacy_cap_to_raw_id.insert(cap_id, raw_id);
                migrated_raw += 1;
            } else if avail == "trashed" {
                let trash_name = format!("raw-{raw_id}.md");
                write_atomic(
                    &staging_vault.path().join(".trash").join(&trash_name),
                    serialized.as_bytes(),
                    None,
                )?;
                let meta_json = serde_json::json!({
                    "kind": "raw",
                    "original_rel_path": raw_rel,
                    "id": raw_id,
                    "title": raw_id,
                    "trashed_at": created_at_ms
                });
                write_json_pretty(
                    &staging_vault
                        .path()
                        .join(".trash")
                        .join(format!("{trash_name}.meta.json")),
                    &meta_json,
                    None,
                )?;
                migrated_trash += 1;
            }
        }
    }

    // 3. Prepare local `state.db` + `history/objects/` for the new vault_id.
    let vault_local_dir = app_dir.join("vaults").join(&vault_id);
    ensure_private_dir(&vault_local_dir)?;
    let state_db = StateDb::open(&vault_local_dir)?;
    let blobs = BlobStore::open(&vault_local_dir)?;

    // Preload pins & collection memberships for memories.
    let pinned_memories: HashSet<String> = {
        let mut stmt = src.prepare("SELECT record_id FROM record_pins WHERE kind='memory'")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?
    };
    let mut mem_collections: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt = src.prepare(
            "SELECT record_id, collection_id FROM collection_entries WHERE kind='memory'",
        )?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (mem_id, col_id) = row?;
            if let Some(slug) = legacy_col_id_to_slug.get(&col_id) {
                mem_collections
                    .entry(mem_id)
                    .or_default()
                    .push(slug.clone());
            }
        }
    }

    // Preload version -> capture links.
    let mut version_caps: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt = src.prepare("SELECT version_id, capture_id FROM version_captures")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (ver_id, cap_id) = row?;
            version_caps.entry(ver_id).or_default().push(cap_id);
        }
    }

    // 4. Migrate memories (`active` -> `wiki/` + historical versions -> `history/objects/` + `ops`;
    //    `trashed` -> `.trash/`; `merged`/`undone`/`purged` excluded from active `wiki/`).
    let mut used_wiki_norm_keys: HashSet<String> = HashSet::new();
    let mut legacy_ver_to_wiki: HashMap<String, (String, String, String)> = HashMap::new(); // ver_id -> (page_id, rel_path, sha256)
    let mut migrated_wiki = 0usize;
    let mut migrated_versions = 0usize;

    {
        let mut mem_stmt = src.prepare(
            "SELECT id, current_version_id, state, created_at, updated_at FROM memories ORDER BY created_at ASC, id ASC",
        )?;
        let mem_rows = mem_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;

        let mut ver_stmt = src.prepare(
            "SELECT id, title, body, actor, created_at FROM memory_versions WHERE memory_id=?1 ORDER BY created_at ASC, id ASC",
        )?;

        for mem_row in mem_rows {
            let (mem_id, cur_ver_opt, state, mem_created, mem_updated) = mem_row?;
            if !matches!(state.as_str(), "active" | "trashed") {
                continue;
            }
            let Some(cur_ver_id) = cur_ver_opt else {
                continue;
            };

            let versions: Vec<LegacyVersionRow> = ver_stmt
                .query_map([&mem_id], |r| {
                    Ok(LegacyVersionRow {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        body: r.get(2)?,
                        actor: r.get(3)?,
                        created_at: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let Some(current) = versions.iter().find(|v| v.id == cur_ver_id) else {
                continue;
            };
            let (Some(cur_title), Some(cur_body)) = (&current.title, &current.body) else {
                continue;
            };

            let page_id = layout::generate_page_id();
            let rel_path = layout::allocate_wiki_rel_path(
                staging_vault.path(),
                &used_wiki_norm_keys,
                cur_title,
            );
            used_wiki_norm_keys.insert(norm_path_key(&rel_path));

            let mut cols = mem_collections.remove(&mem_id).unwrap_or_default();
            cols.sort();
            cols.dedup();
            let pinned = pinned_memories.contains(&mem_id);

            let build_doc =
                |ver_id: &str, title: &str, body: &str, ts_ms: i64| -> (String, WikiFrontmatter) {
                    let mut sources = Vec::new();
                    let mut has_imported = false;
                    if let Some(caps) = version_caps.get(ver_id) {
                        for cid in caps {
                            if imported_cap_ids.contains(cid) {
                                has_imported = true;
                            }
                            if let Some(raw_rel) = legacy_cap_to_raw_rel.get(cid)
                                && !sources.contains(raw_rel)
                            {
                                sources.push(raw_rel.clone());
                            }
                        }
                    }
                    sources.sort();
                    let created_rfc = ms_to_rfc3339(mem_created);
                    let updated_rfc = ms_to_rfc3339(ts_ms);
                    let summary = frontmatter::fallback_summary_from_body(body);
                    let fm = WikiFrontmatter {
                        id: page_id.clone(),
                        title: title.to_owned(),
                        summary,
                        collections: cols.clone(),
                        pinned,
                        has_imported,
                        sources,
                        updated_at: updated_rfc,
                        created_at: Some(created_rfc),
                        extra: vec![(
                            "legacy_memory_id".into(),
                            format!(
                                "legacy_memory_id: {}",
                                frontmatter::format_yaml_scalar(&mem_id)
                            ),
                        )],
                    };
                    let doc = frontmatter::serialize_wiki_doc(&fm, body);
                    (doc, fm)
                };

            // Use `current.created_at` identically for disk file and `ver.id == cur_ver_id`
            // history blob so 1-click Undo on the latest migrated version matches disk SHA-256!
            let (cur_doc, _cur_fm) =
                build_doc(&cur_ver_id, cur_title, cur_body, current.created_at);

            if state == "trashed" {
                let slug = layout::slugify_title(cur_title);
                let trash_name = format!(
                    "{}-{}-{}.md",
                    Local::now().format("%Y%m%d-%H%M%S"),
                    slug,
                    layout::random_crockford(4)
                );
                write_atomic(
                    &staging_vault.path().join(".trash").join(&trash_name),
                    cur_doc.as_bytes(),
                    None,
                )?;
                let meta_json = serde_json::json!({
                    "kind": "wiki",
                    "original_rel_path": rel_path,
                    "id": page_id,
                    "title": cur_title,
                    "trashed_at": mem_updated
                });
                write_json_pretty(
                    &staging_vault
                        .path()
                        .join(".trash")
                        .join(format!("{trash_name}.meta.json")),
                    &meta_json,
                    None,
                )?;
                migrated_trash += 1;
                continue;
            }

            // Active wiki page -> write to staging `wiki/`.
            write_atomic(
                &staging_vault.path().join(&rel_path),
                cur_doc.as_bytes(),
                None,
            )?;
            let cur_hash = sha256_hex(cur_doc.as_bytes());
            legacy_ver_to_wiki.insert(
                cur_ver_id.clone(),
                (page_id.clone(), rel_path.clone(), cur_hash),
            );
            migrated_wiki += 1;

            // Import every non-erased version chronologically into `history/objects/` + `state.db.ops`.
            let mut prev_hash: Option<String> = None;
            let mut prev_meta: Option<PageMetaSnapshot> = None;
            let mut sdb = state_db.connect()?;
            let tx = sdb.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for ver in &versions {
                let (Some(v_title), Some(v_body)) = (&ver.title, &ver.body) else {
                    continue;
                };
                let (v_doc, v_fm) = build_doc(&ver.id, v_title, v_body, ver.created_at);
                let v_hash = blobs.put(v_doc.as_bytes())?;
                legacy_ver_to_wiki
                    .entry(ver.id.clone())
                    .or_insert_with(|| (page_id.clone(), rel_path.clone(), v_hash.clone()));

                let v_meta = PageMetaSnapshot {
                    title: v_fm.title.clone(),
                    collections: v_fm.collections.clone(),
                    pinned: v_fm.pinned,
                    summary: v_fm.summary.clone(),
                };
                let op_id = Uuid::new_v4().to_string();
                let req_id = format!("legacy-ver-{}", ver.id);
                let fp = sha256_bytes(req_id.as_bytes()).to_vec();
                let actor = if ver.actor == "ai" { "ai" } else { "user" };
                let op_kind = if prev_hash.is_none() {
                    "create"
                } else {
                    "update"
                };
                let touched_json =
                    serde_json::to_string(&vec![&rel_path]).map_err(|_| VaultError::Invalid)?;
                let before_meta_json = prev_meta
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|_| VaultError::Invalid)?;
                let after_meta_json =
                    serde_json::to_string(&v_meta).map_err(|_| VaultError::Invalid)?;

                tx.execute(
                    "INSERT INTO ops(op_id, request_id, fingerprint, batch_id, turn_id, actor, action, status, summary, raw_ids_json, touched_paths_json, created_at, undone_by_op_id)
                     VALUES(?1, ?2, ?3, NULL, NULL, ?4, 'edit', 'applied', ?5, '[]', ?6, ?7, NULL)",
                    params![
                        op_id,
                        req_id,
                        fp,
                        actor,
                        "",
                        touched_json,
                        ver.created_at
                    ],
                )?;
                tx.execute(
                    "INSERT INTO op_changes(op_id, seq, rel_path, record_kind, record_id, op_kind, before_exists, before_sha256, after_exists, after_sha256, before_meta_json, after_meta_json, blob_pruned)
                     VALUES(?1, 0, ?2, 'wiki', ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, 0)",
                    params![
                        op_id,
                        rel_path,
                        page_id,
                        op_kind,
                        i64::from(prev_hash.is_some()),
                        prev_hash,
                        v_hash,
                        before_meta_json,
                        after_meta_json
                    ],
                )?;
                prev_hash = Some(v_hash);
                prev_meta = Some(v_meta);
                migrated_versions += 1;
            }
            tx.commit()?;
        }
    }

    // 5. Migrate conversations, turns, messages, remapped citations, and workspace_drafts -> `state.db`.
    let migrated_conversations = migrate_conversations_and_drafts(
        &src,
        &state_db,
        &legacy_col_id_to_slug,
        &legacy_ver_to_wiki,
        &legacy_cap_to_raw_id,
        &legacy_cap_to_raw_rel,
    )?;

    // 6. Build disposable `cache.db` and deterministic `index.md` on staged Vault before publishing.
    let (cache_db, _) = CacheDb::open_or_recreate(&vault_local_dir, &vault_id)?;
    cache_db.force_rebuild(staging_vault.path(), Some(&state_db), Some(&blobs))?;
    let entries = cache_db.index_page_entries()?;
    let generated = index_gen::generate_index(&entries, &vault_meta.collections, false);
    index_gen::write_index_if_changed(staging_vault.path(), &generated)?;

    // 7. Publish staged Vault to `target_vault_root`.
    // Target was validated as empty or a freshly-initialized empty Vault above.
    if target_vault_root.exists() {
        if !layout::is_empty_or_fresh_empty_vault(target_vault_root)? {
            return Err(VaultError::DestinationExists);
        }
        fs::remove_dir_all(target_vault_root)?;
    }
    if let Some(parent) = target_vault_root.parent() {
        fs::create_dir_all(parent)?;
    }
    move_dir_cross_fs(staging_vault.path(), target_vault_root)?;

    let canonical_target = fs::canonicalize(target_vault_root)?;
    state_db.set_meta("last_canonical_path", &canonical_target.to_string_lossy())?;
    state_db.set_meta("vault_id", &vault_id)?;
    VaultConfig {
        vault_path: canonical_target,
    }
    .save(app_dir)?;

    // Close readonly handle before moving original `memivy.db` into `<app_dir>/legacy/`.
    drop(src);
    let legacy_dir = app_dir.join("legacy");
    ensure_private_dir(&legacy_dir)?;
    let ts = Local::now().format("%Y%m%d-%H%M%S");
    let backup_path = legacy_dir.join(format!("memivy-v0.1.14-backup-{ts}.db"));
    fs::rename(&legacy_db_path, &backup_path)?;
    for suffix in ["-wal", "-shm"] {
        let side = app_dir.join(format!("memivy.db{suffix}"));
        if side.is_file() {
            let _ = fs::rename(
                &side,
                legacy_dir.join(format!("memivy-v0.1.14-backup-{ts}.db{suffix}")),
            );
        }
    }

    // Optionally clean obsolete ~640 MB Qwen3-Embedding cache (NEVER touches Qwen3-ASR!).
    let freed_embedding_cache_bytes = if clean_embedding_cache {
        if let Some(cache_root) = model_cache_dir {
            model_cache::clear_obsolete_embedding_cache(cache_root).unwrap_or(0)
        } else if let Ok(cache_root) = model_cache::model_cache_root() {
            model_cache::clear_obsolete_embedding_cache(&cache_root).unwrap_or(0)
        } else {
            0
        }
    } else {
        0
    };

    Ok(LegacyMigrationResult {
        migrated_wiki,
        migrated_raw,
        migrated_versions,
        migrated_trash,
        migrated_conversations,
        backup_path,
        freed_embedding_cache_bytes,
    })
}

fn migrate_conversations_and_drafts(
    src: &Connection,
    state_db: &StateDb,
    col_map: &HashMap<String, String>,
    ver_to_wiki: &HashMap<String, (String, String, String)>,
    cap_to_raw_id: &HashMap<String, String>,
    cap_to_raw_rel: &HashMap<String, String>,
) -> Result<usize> {
    let mut conv_col: HashMap<String, String> = HashMap::new();
    {
        let mut stmt =
            src.prepare("SELECT conversation_id, collection_id FROM conversation_collections")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (cid, col) = row?;
            if let Some(slug) = col_map.get(&col) {
                conv_col.insert(cid, slug.clone());
            }
        }
    }

    let mut dst = state_db.connect()?;
    let tx = dst.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut conv_count = 0usize;

    {
        let mut stmt = src.prepare(
            "SELECT id, title, draft, created_at, updated_at, summary, summary_through_seq, title_generated
             FROM conversations",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })?;
        for row in rows {
            let (id, title, draft, created_at, updated_at, summary, sum_seq, title_gen) = row?;
            let col_slug = conv_col.get(&id).cloned();
            tx.execute(
                "INSERT OR IGNORE INTO conversations(id, title, collection_id, draft, summary, summary_through_seq, title_generated, created_at, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![id, title, col_slug, draft, summary, sum_seq, title_gen, created_at, updated_at],
            )?;
            conv_count += 1;
        }
    }

    {
        let mut stmt = src.prepare(
            "SELECT id, conversation_id, fingerprint, input_origin, follow_ups, progress FROM turns",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        let ts = now_ms();
        for row in rows {
            let (id, conv_id, fp, origin, follow_ups, progress) = row?;
            tx.execute(
                "INSERT OR IGNORE INTO turns(id, conversation_id, fingerprint, active_attempt, protocol_messages, focused_paths, input_origin, follow_ups, progress, lint_findings_json, created_at)
                 VALUES(?1, ?2, ?3, NULL, '[]', '[]', ?4, ?5, ?6, NULL, ?7)",
                params![id, conv_id, fp, origin, follow_ups, progress, ts],
            )?;
        }
    }

    {
        let mut stmt = src.prepare(
            "SELECT id, turn_id, conversation_id, role, text, status, error_code, created_at
             FROM messages ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })?;
        for row in rows {
            let (id, turn_id, conv_id, role, text, status, err_code, created_at) = row?;
            // Interrupted/processing messages from a pre-upgrade DB settle as interrupted.
            let safe_status = if role == "assistant" && status == "processing" {
                "interrupted"
            } else {
                status.as_str()
            };
            // Rewrite legacy inline citation links (`memivy://source/version/<id>` and
            // `memivy://source/capture/<id>`) to stable Vault URIs (`memivy://wiki/<page_id>`
            // and `memivy://raw/<raw_id>`).
            let rewritten_text =
                rewrite_legacy_message_citations(&text, ver_to_wiki, cap_to_raw_id);
            tx.execute(
                "INSERT OR IGNORE INTO messages(id, turn_id, conversation_id, role, text, status, error_code, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![id, turn_id, conv_id, role, rewritten_text, safe_status, err_code, created_at],
            )?;
        }
    }

    {
        let mut stmt = src.prepare("SELECT message_id, kind, source_id FROM message_citations")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (msg_id, kind, source_id) = row?;
            if kind == "version" {
                if let Some((page_id, rel_path, sha)) = ver_to_wiki.get(&source_id) {
                    tx.execute(
                        "INSERT OR IGNORE INTO message_citations(message_id, kind, target_id, cited_sha256, cited_rel_path)
                         VALUES(?1, 'wiki', ?2, ?3, ?4)",
                        params![msg_id, page_id, sha, rel_path],
                    )?;
                }
            } else if kind == "capture"
                && let Some(raw_id) = cap_to_raw_id.get(&source_id)
            {
                let rel = cap_to_raw_rel.get(&source_id).cloned();
                tx.execute(
                    "INSERT OR IGNORE INTO message_citations(message_id, kind, target_id, cited_sha256, cited_rel_path)
                     VALUES(?1, 'raw', ?2, NULL, ?3)",
                    params![msg_id, raw_id, rel],
                )?;
            }
        }
    }

    {
        let mut stmt = src.prepare("SELECT key, payload FROM workspace_drafts")?;
        let ts = now_ms();
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (key, payload) = row?;
            tx.execute(
                "INSERT OR IGNORE INTO workspace_drafts(key, payload, updated_at) VALUES(?1, ?2, ?3)",
                params![key, payload, ts],
            )?;
        }
    }

    tx.commit()?;
    Ok(conv_count)
}

fn rewrite_legacy_message_citations(
    text: &str,
    ver_to_wiki: &HashMap<String, (String, String, String)>,
    cap_to_raw_id: &HashMap<String, String>,
) -> String {
    const VER_PREFIX: &str = "memivy://source/version/";
    const CAP_PREFIX: &str = "memivy://source/capture/";
    if !text.contains("memivy://source/") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("memivy://source/") {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        if let Some(after_prefix) = tail.strip_prefix(VER_PREFIX) {
            let id_len = after_prefix
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(after_prefix.len());
            let old_id = &after_prefix[..id_len];
            if let Some((page_id, _, _)) = ver_to_wiki.get(old_id) {
                out.push_str("memivy://wiki/");
                out.push_str(page_id);
            } else {
                out.push_str(VER_PREFIX);
                out.push_str(old_id);
            }
            rest = &after_prefix[id_len..];
        } else if let Some(after_prefix) = tail.strip_prefix(CAP_PREFIX) {
            let id_len = after_prefix
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .unwrap_or(after_prefix.len());
            let old_id = &after_prefix[..id_len];
            if let Some(raw_id) = cap_to_raw_id.get(old_id) {
                out.push_str("memivy://raw/");
                out.push_str(raw_id);
            } else {
                out.push_str(CAP_PREFIX);
                out.push_str(old_id);
            }
            rest = &after_prefix[id_len..];
        } else {
            out.push_str("memivy://source/");
            rest = &tail["memivy://source/".len()..];
        }
    }
    out.push_str(rest);
    out
}

fn map_legacy_origin(
    source_json: Option<&str>,
) -> (
    RawOrigin,
    String,
    Authorship,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let parsed = source_json.and_then(|s| serde_json::from_str::<LegacyOrigin>(s).ok());
    match parsed {
        Some(LegacyOrigin::Imported { file_name }) => (
            RawOrigin::Imported,
            "Import".into(),
            Authorship::ImportedUnknown,
            None,
            None,
            Some(file_name),
        ),
        Some(LegacyOrigin::User { app, project, uri }) => {
            (RawOrigin::User, app, Authorship::User, project, uri, None)
        }
        Some(LegacyOrigin::Agent { app, project, uri }) => {
            (RawOrigin::Mcp, app, Authorship::User, project, uri, None)
        }
        Some(LegacyOrigin::Conversation { .. }) => (
            RawOrigin::Discussion,
            "Memivy".into(),
            Authorship::User,
            None,
            None,
            None,
        ),
        Some(LegacyOrigin::Discussion {
            app, project, uri, ..
        }) => (
            RawOrigin::Discussion,
            app,
            Authorship::User,
            project,
            uri,
            None,
        ),
        None => (
            RawOrigin::User,
            "Memivy".into(),
            Authorship::User,
            None,
            None,
            None,
        ),
    }
}

fn ms_to_rfc3339(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Local::now)
        .to_rfc3339()
}
