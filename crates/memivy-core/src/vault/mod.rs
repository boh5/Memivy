//! Clean-sheet LLM Wiki `VaultStore` core.
//!
//! Architecture summary (Final Canonical Contract #8/#10/#13/#15):
//! - User Vault (`raw/`, `wiki/`, `index.md`, `.trash/`, `.memivy/`): 100% portable plain
//!   Markdown + tiny JSON metadata. Zero `.git`, zero SQLite, zero lock files, zero API keys.
//! - Local App Support (`<app_dir>/vaults/<vault_id>/`): `write.lock`, disposable FTS5
//!   `cache.db`, durable `state.db` (conversations, drafts, 2PC `ops`/`op_changes`/`pending_ops`),
//!   and gzipped content-addressed `history/objects/`.
pub mod backup;
pub mod cache;
pub mod frontmatter;
pub mod history;
pub mod index_gen;
pub mod layout;
pub mod locks;
pub mod migrate_legacy;
pub mod related;
pub mod state_db;
pub mod types;
pub mod watcher;

pub use backup::{export_vault_zip, inspect_vault_zip, restore_vault_zip};
pub use cache::CacheDb;
pub use history::{
    BlobStore, DEFAULT_GC_MAX_BYTES, DEFAULT_GC_MIN_RECENT_OPS, DEFAULT_GC_MIN_VERSIONS_PER_PAGE,
    DEFAULT_GC_RETENTION_DAYS,
};
pub use layout::{
    FolderKind, VaultConfig, default_vault_root, generate_page_id, generate_raw_id,
    raw_rel_path_from_id, relative_markdown_link, resolve_markdown_link, slugify_collection_id,
    slugify_title, validate_and_classify_vault_dir,
};
pub use locks::{
    MCP_READ_SYNC_LOCK_TIMEOUT, VAULT_WRITE_LOCK_TIMEOUT, VaultAppUpdateGuard, VaultConfigTracker,
    VaultMcpSession, mcp_enabled, open_mcp_session, prepare_app_update, set_mcp_enabled,
};
pub use migrate_legacy::{detect_legacy_db, migrate_legacy_db};
pub use state_db::StateDb;
pub use types::*;
pub use watcher::VaultWatcher;

use crate::fs_util::{
    ensure_private_dir, is_dataless, is_path_evicted_in_icloud, norm_path_key, normalize_nfc,
    normalize_rel_path, sha256_bytes, sha256_hex, write_atomic, write_atomic_noclobber,
};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const MAX_NOTE_BYTES: usize = 128 * 1024;
pub const MAX_TITLE_BYTES: usize = 200;
pub const MAX_CONTEXT_BYTES: usize = 1024;
pub const MAX_COLLECTIONS: usize = 100;
pub const MAX_IMPORT_FILES: usize = 32;
pub const MAX_IMPORT_TOTAL_BYTES: usize = 2 * 1024 * 1024;

/// Primary facade for Memivy's clean-sheet LLM Wiki storage, versioning, and search engine.
#[derive(Clone, Debug)]
pub struct VaultStore {
    app_dir: PathBuf,
    vault_root: PathBuf,
    vault_local_dir: PathBuf,
    vault_id: String,
    is_dev: bool,
    state_db: StateDb,
    cache_db: CacheDb,
    blobs: BlobStore,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TrashSidecarMeta {
    kind: RecordKind,
    original_rel_path: String,
    id: String,
    title: String,
    trashed_at: i64,
}

impl VaultStore {
    /// Open (or initialize) a `VaultStore` rooted at `vault_root_override` (or configured
    /// `<app_dir>/vault.json`, or default Vault root).
    /// Runs Finder-copy `vault_id` collision guard, 2PC crash recovery, incremental sync,
    /// deterministic `index.md` check, and lazy GC.
    pub fn open(
        app_dir: impl AsRef<Path>,
        vault_root_override: Option<&Path>,
        is_dev: bool,
    ) -> Result<Self> {
        let app_dir_raw = app_dir.as_ref();
        ensure_private_dir(app_dir_raw)?;
        let app_dir = fs::canonicalize(app_dir_raw)?;

        let home = dirs::home_dir().ok_or(VaultError::InvalidVaultPath)?;
        let qa_isolated = layout::is_qa_isolated_app_dir(&app_dir, &home);
        let chosen = match vault_root_override {
            Some(path) => path.to_path_buf(),
            None => match VaultConfig::read(&app_dir)? {
                Some(cfg) => cfg.vault_path,
                None => default_vault_root(&app_dir, &home, is_dev, qa_isolated),
            },
        };
        if !chosen.is_absolute() {
            return Err(VaultError::InvalidVaultPath);
        }
        if is_dev {
            layout::ensure_dev_not_touching_prod(&chosen, &home)?;
        }

        layout::ensure_vault_dirs(&chosen)?;
        let vault_root = fs::canonicalize(&chosen)?;

        let app_dir_for_guard = app_dir.clone();
        let (meta, _forked) = layout::load_or_init_vault_meta(&vault_root, move |vid| {
            StateDb::read_last_canonical_path_readonly(&app_dir_for_guard.join("vaults").join(vid))
        })?;

        let vault_local_dir = app_dir.join("vaults").join(&meta.vault_id);
        ensure_private_dir(&vault_local_dir)?;

        let _write_guard = locks::vault_write_lock(&vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;

        let state_db = StateDb::open(&vault_local_dir)?;
        state_db.set_meta("last_canonical_path", &vault_root.to_string_lossy())?;
        state_db.set_meta("vault_id", &meta.vault_id)?;

        let blobs = BlobStore::open(&vault_local_dir)?;
        let (rolled_fwd, rolled_back) =
            history::recover_pending_ops(&vault_root, &state_db, &blobs)?;

        let (cache_db, _rebuilt) = CacheDb::open_or_recreate(&vault_local_dir, &meta.vault_id)?;
        let store = Self {
            app_dir,
            vault_root,
            vault_local_dir,
            vault_id: meta.vault_id,
            is_dev,
            state_db,
            cache_db,
            blobs,
        };

        let summary = store.cache_db.sync_from_disk(
            &store.vault_root,
            Some(&store.state_db),
            Some(&store.blobs),
            false,
        )?;
        if rolled_fwd > 0
            || rolled_back > 0
            || summary.wiki_metadata_changed
            || !store.vault_root.join(layout::INDEX_REL).is_file()
        {
            store.regenerate_index_unlocked()?;
        }

        // Lazy retention GC (no-op if under 256 MiB).
        let _ = history::run_gc_with_policy(
            &store.state_db,
            &store.blobs,
            DEFAULT_GC_MAX_BYTES,
            DEFAULT_GC_RETENTION_DAYS,
            DEFAULT_GC_MIN_VERSIONS_PER_PAGE,
            DEFAULT_GC_MIN_RECENT_OPS,
        );

        Ok(store)
    }

    /// Open a `VaultStore` for an MCP session, honoring `<app_dir>/vault.json`.
    pub fn open_for_mcp(app_dir: impl AsRef<Path>) -> Result<(Self, VaultMcpSession)> {
        let app_dir = app_dir.as_ref();
        ensure_private_dir(app_dir)?;
        let session = locks::open_mcp_session(app_dir)?;
        let is_dev = app_dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "com.memivy.app.dev");
        let store = Self::open(app_dir, None, is_dev)?;
        Ok((store, session))
    }

    pub fn app_dir(&self) -> &Path {
        &self.app_dir
    }

    pub fn vault_root(&self) -> &Path {
        &self.vault_root
    }

    pub fn vault_local_dir(&self) -> &Path {
        &self.vault_local_dir
    }

    pub fn vault_id(&self) -> &str {
        &self.vault_id
    }

    pub fn state_db(&self) -> &StateDb {
        &self.state_db
    }

    pub fn cache_db(&self) -> &CacheDb {
        &self.cache_db
    }

    pub fn blob_store(&self) -> &BlobStore {
        &self.blobs
    }

    /// Switch or move the active Vault to `target_dir` after validating forbidden roots
    /// and draining MCP via exclusive `mcp-admission` + `mcp` + old `write.lock`.
    pub fn switch_vault(
        &self,
        target_dir: &Path,
        mode: VaultSwitchMode,
        home: &Path,
        prod_vault: Option<&Path>,
    ) -> Result<Self> {
        let (resolved, kind) = validate_and_classify_vault_dir(
            target_dir,
            &self.app_dir,
            home,
            self.is_dev,
            prod_vault,
        )?;
        if resolved == self.vault_root {
            return Ok(self.clone());
        }

        let _mcp_gate = locks::mcp_root_lock(&self.app_dir, true)?;
        let _old_write = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;

        match mode {
            VaultSwitchMode::Move => {
                if kind != FolderKind::EmptyDir {
                    return Err(VaultError::DestinationExists);
                }
                backup::copy_dir_recursive(&self.vault_root, &resolved)?;
                let canonical_new = fs::canonicalize(&resolved)?;
                // Update last_canonical_path so opening the moved vault keeps its vault_id
                // instead of triggering the Finder-copy fork guard.
                self.state_db
                    .set_meta("last_canonical_path", &canonical_new.to_string_lossy())?;
                VaultConfig {
                    vault_path: canonical_new.clone(),
                }
                .save(&self.app_dir)?;
                drop(_old_write);
                drop(_mcp_gate);
                Self::open(&self.app_dir, Some(&canonical_new), self.is_dev)
            }
            VaultSwitchMode::Switch => {
                layout::ensure_vault_dirs(&resolved)?;
                let canonical_new = fs::canonicalize(&resolved)?;
                VaultConfig {
                    vault_path: canonical_new.clone(),
                }
                .save(&self.app_dir)?;
                drop(_old_write);
                drop(_mcp_gate);
                Self::open(&self.app_dir, Some(&canonical_new), self.is_dev)
            }
        }
    }

    // =========================================================================
    // Capture & Import (`raw/` write-once immutable)
    // =========================================================================

    /// Capture an immutable `raw/` original note (`<100ms`, zero LLM, works offline).
    /// Idempotent on `request_id`: identical `(request_id, text)` returns the existing capture;
    /// different text for an existing `request_id` returns `VaultError::RequestConflict`.
    pub fn capture_raw(&self, req: &CaptureRawRequest) -> Result<CaptureRawResult> {
        validate_raw_capture_request(req)?;
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;

        let body_sha256 = sha256_hex(req.text.trim_end_matches(['\r', '\n']).as_bytes());
        if let Some(ref rid) = req.request_id
            && let Some(existing) = self.cache_db.find_raw_by_request_id(rid)?
        {
            if existing.body_sha256 != body_sha256 {
                return Err(VaultError::RequestConflict);
            }
            return Ok(CaptureRawResult {
                raw_id: existing.raw_id,
                rel_path: existing.rel_path,
                content_sha256: existing.content_sha256,
                created_at: existing.created_at,
                duplicate: true,
            });
        }

        let now = Local::now();
        let created_at = now.timestamp_millis();
        let mut raw_id = generate_raw_id(now);
        let mut rel_path = raw_rel_path_from_id(&raw_id)?;
        let mut abs_path = layout::safe_vault_join(&self.vault_root, &rel_path)?;
        while abs_path.exists() {
            raw_id = generate_raw_id(now);
            rel_path = raw_rel_path_from_id(&raw_id)?;
            abs_path = layout::safe_vault_join(&self.vault_root, &rel_path)?;
        }

        let fm = RawFrontmatter {
            id: raw_id.clone(),
            request_id: req.request_id.clone(),
            created_at: now.to_rfc3339(),
            origin: req.origin,
            source_app: req.source_app.trim().to_owned(),
            authorship: req.authorship,
            project: req.project.clone().filter(|s| !s.trim().is_empty()),
            session_uri: req.session_uri.clone().filter(|s| !s.trim().is_empty()),
            file_name: req.file_name.clone().filter(|s| !s.trim().is_empty()),
            title: req.title.clone().filter(|s| !s.trim().is_empty()),
            context: req.context.clone().filter(|s| !s.trim().is_empty()),
            extra: Vec::new(),
        };
        let serialized = frontmatter::serialize_raw_doc(&fm, &req.text);
        let content_sha256 = sha256_hex(serialized.as_bytes());
        write_atomic_noclobber(&abs_path, serialized.as_bytes(), None)?;
        self.cache_db
            .upsert_raw_file_now(&self.vault_root, &rel_path)?;
        self.cache_db.emit_ui_change("inbox", &raw_id, false)?;

        Ok(CaptureRawResult {
            raw_id,
            rel_path,
            content_sha256,
            created_at,
            duplicate: false,
        })
    }

    /// Batch import local `.md`/`.txt` files directly into `raw/YYYY-MM/` as `origin: imported`,
    /// `authorship: imported_unknown`, with exact `body_sha256` deduplication. Never auto-compiles.
    pub fn import_files(&self, req: &ImportFilesRequest) -> Result<ImportFilesResult> {
        if req.request_id.trim().is_empty()
            || req.files.is_empty()
            || req.files.len() > MAX_IMPORT_FILES
        {
            return Err(VaultError::Invalid);
        }
        let mut total_bytes = 0usize;
        for f in &req.files {
            validate_import_file_name(&f.file_name)?;
            if f.text.len() > MAX_NOTE_BYTES
                || f.text.trim_start_matches('\u{feff}').trim().is_empty()
                || f.text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
            {
                return Err(VaultError::Invalid);
            }
            total_bytes += f.text.len();
        }
        if total_bytes > MAX_IMPORT_TOTAL_BYTES {
            return Err(VaultError::Invalid);
        }

        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let mut items = Vec::with_capacity(req.files.len());
        let mut prepared_files = Vec::new();
        let mut created_raw_ids = Vec::new();
        let mut seen_in_batch: std::collections::HashMap<(String, String), (String, String)> =
            std::collections::HashMap::new();
        let now = Local::now();

        for file in &req.files {
            let clean_text = file.text.strip_prefix('\u{feff}').unwrap_or(&file.text);
            let norm_text = clean_text.trim_end_matches(['\r', '\n']);
            let body_sha = sha256_hex(norm_text.as_bytes());
            if let Some((dup_id, dup_rel)) = seen_in_batch
                .get(&(body_sha.clone(), norm_text.to_owned()))
                .cloned()
                .or(self
                    .cache_db
                    .find_imported_duplicate(&body_sha, norm_text)?)
            {
                items.push(ImportedFileOutcome {
                    file_name: file.file_name.clone(),
                    status: ImportItemStatus::Duplicate,
                    raw_id: dup_id,
                    rel_path: dup_rel,
                });
                continue;
            }
            let mut raw_id = generate_raw_id(now);
            let mut rel_path = raw_rel_path_from_id(&raw_id)?;
            while layout::safe_vault_join(&self.vault_root, &rel_path)?.exists()
                || prepared_files
                    .iter()
                    .any(|p: &history::PreparedFileWrite| p.rel_path == rel_path)
            {
                raw_id = generate_raw_id(now);
                rel_path = raw_rel_path_from_id(&raw_id)?;
            }
            seen_in_batch.insert(
                (body_sha, norm_text.to_owned()),
                (raw_id.clone(), rel_path.clone()),
            );
            let fm = RawFrontmatter {
                id: raw_id.clone(),
                request_id: None,
                created_at: now.to_rfc3339(),
                origin: RawOrigin::Imported,
                source_app: "Import".into(),
                authorship: Authorship::ImportedUnknown,
                project: None,
                session_uri: None,
                file_name: Some(file.file_name.clone()),
                title: None,
                context: None,
                extra: Vec::new(),
            };
            let doc = frontmatter::serialize_raw_doc(&fm, clean_text);
            created_raw_ids.push(raw_id.clone());
            prepared_files.push(history::PreparedFileWrite {
                rel_path: rel_path.clone(),
                record_kind: Some(RecordKind::Raw),
                record_id: Some(raw_id.clone()),
                op_kind: ChangeOpKind::Create,
                before_bytes: None,
                after_bytes: Some(doc.into_bytes()),
                before_meta: None,
                after_meta: None,
                internal_meta: false,
            });
            items.push(ImportedFileOutcome {
                file_name: file.file_name.clone(),
                status: ImportItemStatus::Imported,
                raw_id,
                rel_path,
            });
        }

        let receipt = if prepared_files.is_empty() {
            None
        } else {
            let fp = sha256_bytes(
                serde_json::to_vec(&req.files)
                    .map_err(|_| VaultError::Invalid)?
                    .as_slice(),
            )
            .to_vec();
            let rec = history::commit_2pc(
                &self.vault_root,
                &self.state_db,
                &self.blobs,
                history::CommitPlan {
                    request_id: req.request_id.clone(),
                    fingerprint: fp,
                    batch_id: None,
                    turn_id: None,
                    actor: OpActor::User,
                    action: OpAction::Import,
                    summary: format!("Imported {} file(s)", prepared_files.len()),
                    raw_ids: created_raw_ids.clone(),
                    consume_draft_key: None,
                    clear_compile_error_raw_ids: Vec::new(),
                    mark_undone_op_id: None,
                    files: prepared_files.clone(),
                },
            )?;
            for pf in &prepared_files {
                self.cache_db
                    .upsert_raw_file_now(&self.vault_root, &pf.rel_path)?;
            }
            self.cache_db.emit_ui_change("inbox", "*", false)?;
            Some(rec)
        };

        Ok(ImportFilesResult {
            request_id: req.request_id.clone(),
            items,
            receipt,
        })
    }

    /// Mark a raw note as `raw_only` (skip) or `undone` inside `.memivy/raw-overrides.json`.
    pub fn set_raw_override(
        &self,
        raw_id: &str,
        status: RawOverrideStatus,
        reason: &str,
        undone_op_id: Option<String>,
    ) -> Result<()> {
        let raw_rel = self
            .cache_db
            .resolve_raw_path_by_id(raw_id)?
            .ok_or(VaultError::Unavailable)?;
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let mut overrides = layout::load_raw_overrides(&self.vault_root)?;
        overrides.entries.insert(
            raw_rel,
            RawOverrideEntry {
                status,
                reason: reason.to_owned(),
                undone_op_id,
                at: Local::now().to_rfc3339(),
            },
        );
        let bytes = layout::serialize_raw_overrides(&overrides)?;
        write_atomic(
            &self.vault_root.join(layout::RAW_OVERRIDES_REL),
            &bytes,
            None,
        )?;
        self.cache_db.sync_raw_overrides_now(&self.vault_root)?;
        Ok(())
    }

    /// Clear any override (`raw_only` / `undone`) on `raw_id` so the user can manually re-compile it.
    pub fn clear_raw_override(&self, raw_id: &str) -> Result<()> {
        let raw_rel = self
            .cache_db
            .resolve_raw_path_by_id(raw_id)?
            .ok_or(VaultError::Unavailable)?;
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let mut overrides = layout::load_raw_overrides(&self.vault_root)?;
        if overrides.entries.remove(&raw_rel).is_some() {
            let bytes = layout::serialize_raw_overrides(&overrides)?;
            write_atomic(
                &self.vault_root.join(layout::RAW_OVERRIDES_REL),
                &bytes,
                None,
            )?;
            self.cache_db.sync_raw_overrides_now(&self.vault_root)?;
        }
        self.state_db.clear_compile_error(raw_id)?;
        Ok(())
    }

    pub fn record_compile_error(&self, raw_id: &str, error_code: &str) -> Result<()> {
        let raw_rel = self
            .cache_db
            .resolve_raw_path_by_id(raw_id)?
            .ok_or(VaultError::Unavailable)?;
        self.state_db
            .record_compile_error(raw_id, &raw_rel, error_code)?;
        self.cache_db.emit_ui_change("inbox", raw_id, false)?;
        Ok(())
    }

    pub fn clear_compile_error(&self, raw_id: &str) -> Result<()> {
        self.state_db.clear_compile_error(raw_id)?;
        self.cache_db.emit_ui_change("inbox", raw_id, false)?;
        Ok(())
    }

    // =========================================================================
    // Atomic Multi-File Wiki Mutations, Edits, Undo & History
    // =========================================================================

    /// Apply one or more `WikiMutationOp`s atomically with per-file SHA-256 CAS checks,
    /// active-draft checks, `SF_DATALESS` checks, monotonic `sources` union, dynamic
    /// `has_imported` computation, deterministic `index.md` regen, and 2PC undoable receipt.
    pub fn apply_ops(&self, req: &CommitOpsRequest) -> Result<OpReceipt> {
        if req.request_id.trim().is_empty() || req.ops.is_empty() {
            return Err(VaultError::Invalid);
        }
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;

        let fp = sha256_bytes(
            serde_json::to_vec(req)
                .map_err(|_| VaultError::Invalid)?
                .as_slice(),
        )
        .to_vec();
        if let Some((existing, old_fp)) = self.state_db.read_op_by_request_id(&req.request_id)? {
            if old_fp != fp {
                return Err(VaultError::RequestConflict);
            }
            return Ok(existing);
        }

        let mut existing_norm_keys = self.cache_db.all_wiki_norm_keys()?;
        let mut prepared_files: Vec<history::PreparedFileWrite> = Vec::new();
        let mut touched_wiki_paths: Vec<String> = Vec::new();
        let mut touched_in_batch: HashSet<String> = HashSet::new();
        let now_rfc = Local::now().to_rfc3339();
        let now_ms = state_db::now_ms();

        for op in &req.ops {
            match op {
                WikiMutationOp::Create {
                    slug_hint,
                    title,
                    summary,
                    collections,
                    pinned,
                    sources,
                    body,
                } => {
                    validate_wiki_title_and_body(title, body)?;
                    let base = slug_hint.as_deref().unwrap_or(title);
                    let rel_path =
                        layout::allocate_wiki_rel_path(&self.vault_root, &existing_norm_keys, base);
                    existing_norm_keys.insert(norm_path_key(&rel_path));

                    let page_id = generate_page_id();
                    let norm_sources = normalize_and_dedup_sources(&rel_path, sources);
                    let has_imported = self.any_source_imported(&norm_sources)?;
                    let mut cols = normalize_collections(collections);
                    cols.sort();
                    cols.dedup();
                    let sum = if summary.trim().is_empty() {
                        frontmatter::fallback_summary_from_body(body)
                    } else {
                        frontmatter::sanitize_summary(summary)
                    };
                    let fm = WikiFrontmatter {
                        id: page_id.clone(),
                        title: normalize_nfc(title.trim()),
                        summary: sum.clone(),
                        collections: cols.clone(),
                        pinned: *pinned,
                        has_imported,
                        sources: norm_sources,
                        updated_at: now_rfc.clone(),
                        created_at: Some(now_rfc.clone()),
                        extra: Vec::new(),
                    };
                    let doc = frontmatter::serialize_wiki_doc(&fm, body);
                    prepared_files.push(history::PreparedFileWrite {
                        rel_path: rel_path.clone(),
                        record_kind: Some(RecordKind::Wiki),
                        record_id: Some(page_id),
                        op_kind: ChangeOpKind::Create,
                        before_bytes: None,
                        after_bytes: Some(doc.into_bytes()),
                        before_meta: None,
                        after_meta: Some(PageMetaSnapshot {
                            title: fm.title,
                            collections: cols,
                            pinned: *pinned,
                            summary: sum,
                        }),
                        internal_meta: false,
                    });
                    touched_wiki_paths.push(rel_path);
                }

                WikiMutationOp::Append {
                    rel_path,
                    expected_sha256,
                    append_markdown,
                    new_summary,
                    add_sources,
                } => {
                    let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
                    if !touched_in_batch.insert(norm.clone()) || append_markdown.trim().is_empty() {
                        return Err(VaultError::Invalid);
                    }
                    let (before_bytes, parsed) = self.load_and_verify_wiki_for_cas(
                        &norm,
                        expected_sha256,
                        req.consume_draft_key.as_deref(),
                        req.actor == OpActor::Ai,
                    )?;
                    let mut new_body = parsed.body.trim_end().to_owned();
                    if !new_body.is_empty() {
                        new_body.push_str("\n\n");
                    }
                    new_body.push_str(append_markdown.trim());
                    if new_body.len() > MAX_NOTE_BYTES {
                        return Err(VaultError::Invalid);
                    }
                    let mut fm = parsed.frontmatter.clone();
                    let before_meta = PageMetaSnapshot {
                        title: fm.title.clone(),
                        collections: fm.collections.clone(),
                        pinned: fm.pinned,
                        summary: fm.summary.clone(),
                    };
                    if let Some(s) = new_summary
                        && !s.trim().is_empty()
                    {
                        fm.summary = frontmatter::sanitize_summary(s);
                    }
                    // Monotonic sources union (never drop existing provenance).
                    merge_sources(&mut fm.sources, &norm, add_sources);
                    fm.has_imported = self.any_source_imported(&fm.sources)?;
                    fm.updated_at = now_rfc.clone();
                    if fm.id.starts_with("ext:") {
                        fm.id = generate_page_id();
                    }
                    let after_meta = PageMetaSnapshot {
                        title: fm.title.clone(),
                        collections: fm.collections.clone(),
                        pinned: fm.pinned,
                        summary: fm.summary.clone(),
                    };
                    let doc = frontmatter::serialize_wiki_doc(&fm, &new_body);
                    prepared_files.push(history::PreparedFileWrite {
                        rel_path: norm.clone(),
                        record_kind: Some(RecordKind::Wiki),
                        record_id: Some(fm.id),
                        op_kind: ChangeOpKind::Append,
                        before_bytes: Some(before_bytes),
                        after_bytes: Some(doc.into_bytes()),
                        before_meta: Some(before_meta),
                        after_meta: Some(after_meta),
                        internal_meta: false,
                    });
                    touched_wiki_paths.push(norm);
                }

                WikiMutationOp::Update {
                    rel_path,
                    expected_sha256,
                    title,
                    summary,
                    collections,
                    pinned,
                    add_sources,
                    body,
                } => {
                    validate_wiki_title_and_body(title, body)?;
                    let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
                    if !touched_in_batch.insert(norm.clone()) {
                        return Err(VaultError::Invalid);
                    }
                    let (before_bytes, parsed) = self.load_and_verify_wiki_for_cas(
                        &norm,
                        expected_sha256,
                        req.consume_draft_key.as_deref(),
                        req.actor == OpActor::Ai,
                    )?;
                    let mut fm = parsed.frontmatter.clone();
                    let before_meta = PageMetaSnapshot {
                        title: fm.title.clone(),
                        collections: fm.collections.clone(),
                        pinned: fm.pinned,
                        summary: fm.summary.clone(),
                    };
                    fm.title = normalize_nfc(title.trim());
                    fm.summary = if summary.trim().is_empty() {
                        frontmatter::fallback_summary_from_body(body)
                    } else {
                        frontmatter::sanitize_summary(summary)
                    };
                    let mut cols = normalize_collections(collections);
                    cols.sort();
                    cols.dedup();
                    fm.collections = cols;
                    fm.pinned = *pinned;
                    merge_sources(&mut fm.sources, &norm, add_sources);
                    fm.has_imported = self.any_source_imported(&fm.sources)?;
                    fm.updated_at = now_rfc.clone();
                    if fm.id.starts_with("ext:") {
                        fm.id = generate_page_id();
                    }
                    let after_meta = PageMetaSnapshot {
                        title: fm.title.clone(),
                        collections: fm.collections.clone(),
                        pinned: fm.pinned,
                        summary: fm.summary.clone(),
                    };
                    let doc = frontmatter::serialize_wiki_doc(&fm, body);
                    prepared_files.push(history::PreparedFileWrite {
                        rel_path: norm.clone(),
                        record_kind: Some(RecordKind::Wiki),
                        record_id: Some(fm.id),
                        op_kind: ChangeOpKind::Update,
                        before_bytes: Some(before_bytes),
                        after_bytes: Some(doc.into_bytes()),
                        before_meta: Some(before_meta),
                        after_meta: Some(after_meta),
                        internal_meta: false,
                    });
                    touched_wiki_paths.push(norm);
                }

                WikiMutationOp::MergeArchive {
                    source_rel_path,
                    source_expected_sha256,
                    target_rel_path,
                    target_expected_sha256,
                    target_title,
                    target_summary,
                    target_collections,
                    target_pinned,
                    add_sources,
                    target_body,
                } => {
                    validate_wiki_title_and_body(target_title, target_body)?;
                    let src_norm =
                        normalize_rel_path(source_rel_path).map_err(|_| VaultError::Invalid)?;
                    let dst_norm =
                        normalize_rel_path(target_rel_path).map_err(|_| VaultError::Invalid)?;
                    if src_norm == dst_norm
                        || !touched_in_batch.insert(src_norm.clone())
                        || !touched_in_batch.insert(dst_norm.clone())
                    {
                        return Err(VaultError::Invalid);
                    }
                    let (src_bytes, src_parsed) = self.load_and_verify_wiki_for_cas(
                        &src_norm,
                        source_expected_sha256,
                        req.consume_draft_key.as_deref(),
                        req.actor == OpActor::Ai,
                    )?;
                    let (dst_bytes, dst_parsed) = self.load_and_verify_wiki_for_cas(
                        &dst_norm,
                        target_expected_sha256,
                        req.consume_draft_key.as_deref(),
                        req.actor == OpActor::Ai,
                    )?;

                    // Target inherits union of collections, either pinned, and union of sources.
                    let mut dst_fm = dst_parsed.frontmatter.clone();
                    let dst_before_meta = PageMetaSnapshot {
                        title: dst_fm.title.clone(),
                        collections: dst_fm.collections.clone(),
                        pinned: dst_fm.pinned,
                        summary: dst_fm.summary.clone(),
                    };
                    let mut merged_cols = normalize_collections(target_collections);
                    merged_cols.extend(src_parsed.frontmatter.collections.iter().cloned());
                    merged_cols.extend(dst_fm.collections.iter().cloned());
                    merged_cols.sort();
                    merged_cols.dedup();
                    dst_fm.title = normalize_nfc(target_title.trim());
                    dst_fm.summary = if target_summary.trim().is_empty() {
                        frontmatter::fallback_summary_from_body(target_body)
                    } else {
                        frontmatter::sanitize_summary(target_summary)
                    };
                    dst_fm.collections = merged_cols;
                    dst_fm.pinned =
                        *target_pinned || src_parsed.frontmatter.pinned || dst_fm.pinned;
                    merge_sources(
                        &mut dst_fm.sources,
                        &dst_norm,
                        &src_parsed.frontmatter.sources,
                    );
                    merge_sources(&mut dst_fm.sources, &dst_norm, add_sources);
                    dst_fm.has_imported = self.any_source_imported(&dst_fm.sources)?;
                    dst_fm.updated_at = now_rfc.clone();
                    if dst_fm.id.starts_with("ext:") {
                        dst_fm.id = generate_page_id();
                    }
                    let dst_after_meta = PageMetaSnapshot {
                        title: dst_fm.title.clone(),
                        collections: dst_fm.collections.clone(),
                        pinned: dst_fm.pinned,
                        summary: dst_fm.summary.clone(),
                    };
                    let dst_doc = frontmatter::serialize_wiki_doc(&dst_fm, target_body);

                    let src_meta = PageMetaSnapshot {
                        title: src_parsed.frontmatter.title.clone(),
                        collections: src_parsed.frontmatter.collections.clone(),
                        pinned: src_parsed.frontmatter.pinned,
                        summary: src_parsed.frontmatter.summary.clone(),
                    };

                    // Update target page + remove merged source page (restorable via 1-click Undo!).
                    prepared_files.push(history::PreparedFileWrite {
                        rel_path: dst_norm.clone(),
                        record_kind: Some(RecordKind::Wiki),
                        record_id: Some(dst_fm.id),
                        op_kind: ChangeOpKind::MergeArchive,
                        before_bytes: Some(dst_bytes),
                        after_bytes: Some(dst_doc.into_bytes()),
                        before_meta: Some(dst_before_meta),
                        after_meta: Some(dst_after_meta),
                        internal_meta: false,
                    });
                    prepared_files.push(history::PreparedFileWrite {
                        rel_path: src_norm.clone(),
                        record_kind: Some(RecordKind::Wiki),
                        record_id: Some(src_parsed.frontmatter.id.clone()),
                        op_kind: ChangeOpKind::MergeArchive,
                        before_bytes: Some(src_bytes.clone()),
                        after_bytes: None,
                        before_meta: Some(src_meta),
                        after_meta: None,
                        internal_meta: false,
                    });
                    // Also archive merged copy into `.trash/` for extra discoverability if needed.
                    let trash_name = format!(
                        "{}-merged-{}-{}.md",
                        Local::now().format("%Y%m%d-%H%M%S"),
                        slugify_title(&src_parsed.frontmatter.title),
                        layout::random_crockford(4)
                    );
                    let trash_rel = format!(".trash/{trash_name}");
                    let sidecar_rel = format!(".trash/{trash_name}.meta.json");
                    let sidecar = TrashSidecarMeta {
                        kind: RecordKind::Wiki,
                        original_rel_path: src_norm.clone(),
                        id: src_parsed.frontmatter.id,
                        title: src_parsed.frontmatter.title,
                        trashed_at: now_ms,
                    };
                    let sidecar_bytes =
                        serde_json::to_vec_pretty(&sidecar).map_err(|_| VaultError::Invalid)?;
                    prepared_files.push(history::PreparedFileWrite {
                        rel_path: trash_rel,
                        record_kind: None,
                        record_id: None,
                        op_kind: ChangeOpKind::Trash,
                        before_bytes: None,
                        after_bytes: Some(src_bytes),
                        before_meta: None,
                        after_meta: None,
                        internal_meta: true,
                    });
                    prepared_files.push(history::PreparedFileWrite {
                        rel_path: sidecar_rel,
                        record_kind: None,
                        record_id: None,
                        op_kind: ChangeOpKind::MetaOnly,
                        before_bytes: None,
                        after_bytes: Some(sidecar_bytes),
                        before_meta: None,
                        after_meta: None,
                        internal_meta: true,
                    });
                    touched_wiki_paths.push(dst_norm);
                    touched_wiki_paths.push(src_norm);
                }

                WikiMutationOp::UpdateMeta {
                    rel_path,
                    expected_sha256,
                    title,
                    summary,
                    collections,
                    pinned,
                } => {
                    let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
                    if !touched_in_batch.insert(norm.clone()) {
                        return Err(VaultError::Invalid);
                    }
                    let (before_bytes, parsed) = self.load_and_verify_wiki_for_cas(
                        &norm,
                        expected_sha256,
                        req.consume_draft_key.as_deref(),
                        req.actor == OpActor::Ai,
                    )?;
                    let mut fm = parsed.frontmatter.clone();
                    let before_meta = PageMetaSnapshot {
                        title: fm.title.clone(),
                        collections: fm.collections.clone(),
                        pinned: fm.pinned,
                        summary: fm.summary.clone(),
                    };
                    if let Some(t) = title {
                        if t.trim().is_empty() || t.len() > MAX_TITLE_BYTES {
                            return Err(VaultError::Invalid);
                        }
                        fm.title = normalize_nfc(t.trim());
                    }
                    if let Some(s) = summary {
                        fm.summary = frontmatter::sanitize_summary(s);
                    }
                    if let Some(cols) = collections {
                        let mut c = normalize_collections(cols);
                        c.sort();
                        c.dedup();
                        fm.collections = c;
                    }
                    if let Some(p) = pinned {
                        fm.pinned = *p;
                    }
                    fm.updated_at = now_rfc.clone();
                    if fm.id.starts_with("ext:") {
                        fm.id = generate_page_id();
                    }
                    let after_meta = PageMetaSnapshot {
                        title: fm.title.clone(),
                        collections: fm.collections.clone(),
                        pinned: fm.pinned,
                        summary: fm.summary.clone(),
                    };
                    let doc = frontmatter::serialize_wiki_doc(&fm, &parsed.body);
                    prepared_files.push(history::PreparedFileWrite {
                        rel_path: norm.clone(),
                        record_kind: Some(RecordKind::Wiki),
                        record_id: Some(fm.id),
                        op_kind: ChangeOpKind::MetaOnly,
                        before_bytes: Some(before_bytes),
                        after_bytes: Some(doc.into_bytes()),
                        before_meta: Some(before_meta),
                        after_meta: Some(after_meta),
                        internal_meta: false,
                    });
                    touched_wiki_paths.push(norm);
                }
            }
        }

        // If this commit compiles any `raw_ids` that previously had `raw_only` / `undone` overrides
        // (e.g. user clicked manual `[重新整理]`), clear those override entries atomically!
        // Resolve via `cache_db` first so Finder-dropped `raw/*.md` files are handled too.
        if !req.raw_ids.is_empty() {
            let mut overrides = layout::load_raw_overrides(&self.vault_root)?;
            let mut changed_overrides = false;
            for rid in &req.raw_ids {
                let raw_rel = self
                    .cache_db
                    .resolve_raw_path_by_id(rid)?
                    .or_else(|| raw_rel_path_from_id(rid).ok());
                if let Some(rel) = raw_rel
                    && overrides.entries.remove(&rel).is_some()
                {
                    changed_overrides = true;
                }
            }
            if changed_overrides {
                let ov_abs = self.vault_root.join(layout::RAW_OVERRIDES_REL);
                let before_ov = fs::read(&ov_abs).ok();
                let after_ov = layout::serialize_raw_overrides(&overrides)?;
                prepared_files.push(history::PreparedFileWrite {
                    rel_path: layout::RAW_OVERRIDES_REL.into(),
                    record_kind: None,
                    record_id: None,
                    op_kind: ChangeOpKind::MetaOnly,
                    before_bytes: before_ov,
                    after_bytes: Some(after_ov),
                    before_meta: None,
                    after_meta: None,
                    internal_meta: true,
                });
            }
        }

        let receipt = history::commit_2pc(
            &self.vault_root,
            &self.state_db,
            &self.blobs,
            history::CommitPlan {
                request_id: req.request_id.clone(),
                fingerprint: fp,
                batch_id: req.batch_id.clone(),
                turn_id: req.turn_id.clone(),
                actor: req.actor,
                action: req.action,
                summary: req.summary.clone(),
                raw_ids: req.raw_ids.clone(),
                consume_draft_key: req.consume_draft_key.clone(),
                clear_compile_error_raw_ids: req.raw_ids.clone(),
                mark_undone_op_id: None,
                files: prepared_files,
            },
        )?;

        // Update `cache.db` immediately BEFORE releasing `write.lock` (self-write suppression!).
        for path in &touched_wiki_paths {
            self.cache_db.upsert_wiki_file_now(&self.vault_root, path)?;
        }
        self.cache_db.sync_raw_overrides_now(&self.vault_root)?;
        self.regenerate_index_unlocked()?;

        Ok(receipt)
    }

    /// Alias for Lint / staged proposals (re-verifies all target `expected_sha256` & drafts
    /// under `write.lock` and commits ONE atomic 2PC batch).
    pub fn apply_staged_ops(&self, req: &CommitOpsRequest) -> Result<OpReceipt> {
        self.apply_ops(req)
    }

    /// Convenience helper for manual editor saves from the UI.
    #[allow(clippy::too_many_arguments)]
    pub fn edit_wiki_page(
        &self,
        request_id: &str,
        rel_path: &str,
        expected_sha256: &str,
        title: &str,
        summary: &str,
        collections: Vec<String>,
        pinned: bool,
        body: &str,
        consume_draft_key: Option<String>,
    ) -> Result<OpReceipt> {
        self.apply_ops(&CommitOpsRequest {
            request_id: request_id.to_owned(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: format!("Edited {title}"),
            raw_ids: Vec::new(),
            consume_draft_key,
            ops: vec![WikiMutationOp::Update {
                rel_path: rel_path.to_owned(),
                expected_sha256: expected_sha256.to_owned(),
                title: title.to_owned(),
                summary: summary.to_owned(),
                collections,
                pinned,
                add_sources: Vec::new(),
                body: body.to_owned(),
            }],
        })
    }

    /// Execute atomic all-or-nothing 1-click Undo for `op_id`.
    /// Never overwrites newer Memivy edits, external edits, active drafts, dataless files,
    /// or pruned blobs; for Ingest ops, atomically marks raw_ids `undone` in `raw-overrides.json`.
    pub fn undo_op(&self, op_id: &str) -> Result<UndoResult> {
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let cache = &self.cache_db;
        let res = history::undo_op(
            &self.vault_root,
            &self.state_db,
            &self.blobs,
            op_id,
            |rid| cache.resolve_raw_path_by_id(rid).ok().flatten(),
        )?;
        if let Some(ref receipt) = res.receipt {
            for rel in &receipt.touched_paths {
                if rel.starts_with("wiki/") {
                    self.cache_db.upsert_wiki_file_now(&self.vault_root, rel)?;
                } else if rel.starts_with("raw/") {
                    self.cache_db.upsert_raw_file_now(&self.vault_root, rel)?;
                }
            }
            self.cache_db.sync_raw_overrides_now(&self.vault_root)?;
            self.regenerate_index_unlocked()?;
            self.cache_db.emit_ui_change("trash", "*", false)?;
        }
        Ok(res)
    }

    pub fn op_receipt(&self, op_id: &str) -> Result<Option<OpReceipt>> {
        self.state_db.read_op_receipt(op_id)
    }

    pub fn op_changes(&self, op_id: &str) -> Result<Vec<ChangeEntry>> {
        history::load_change_entries(&self.state_db, &self.blobs, op_id)
    }

    pub fn page_history(&self, rel_path: &str, limit: usize) -> Result<Vec<OpReceipt>> {
        let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
        self.state_db.ops_for_page(&norm, limit)
    }

    pub fn turn_receipts(&self, turn_id: &str) -> Result<Vec<OpReceipt>> {
        self.state_db.ops_for_turn(turn_id)
    }

    /// Run history GC with custom policy (primarily for tests & diagnostics).
    pub fn run_history_gc(
        &self,
        max_bytes: u64,
        retention_days: u64,
        min_versions_per_page: usize,
        min_recent_ops: usize,
    ) -> Result<usize> {
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        history::run_gc_with_policy(
            &self.state_db,
            &self.blobs,
            max_bytes,
            retention_days,
            min_versions_per_page,
            min_recent_ops,
        )
    }

    // =========================================================================
    // Collections (`.memivy/vault-meta.json` — rename touches ZERO `.md` files!)
    // =========================================================================

    pub fn list_collections(&self) -> Result<Vec<CollectionInfo>> {
        let meta = self.read_vault_meta()?;
        self.cache_db.list_collections(&meta.collections)
    }

    /// Create or rename a managed collection in `.memivy/vault-meta.json`.
    /// Renaming display `name` or `description` NEVER modifies any `wiki/*.md` file!
    pub fn save_collection(
        &self,
        id: Option<&str>,
        name: &str,
        description: &str,
    ) -> Result<CollectionMeta> {
        let clean_name = normalize_nfc(name.trim());
        if clean_name.is_empty() || clean_name.len() > 100 || description.len() > 500 {
            return Err(VaultError::Invalid);
        }
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let mut meta = self.read_vault_meta()?;
        let result = if let Some(existing_id) = id {
            let duplicate_name = meta
                .collections
                .iter()
                .any(|c| c.id != existing_id && c.name.eq_ignore_ascii_case(&clean_name));
            if duplicate_name {
                return Err(VaultError::CollectionName);
            }
            let Some(col) = meta.collections.iter_mut().find(|c| c.id == existing_id) else {
                return Err(VaultError::Unavailable);
            };
            col.name = clean_name;
            col.description = normalize_nfc(description.trim());
            col.clone()
        } else {
            if meta.collections.len() >= MAX_COLLECTIONS {
                return Err(VaultError::NavigationLimit);
            }
            if meta
                .collections
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(&clean_name))
            {
                return Err(VaultError::CollectionName);
            }
            let base = slugify_collection_id(&clean_name);
            let mut slug = base.clone();
            let mut n = 2usize;
            while meta.collections.iter().any(|c| c.id == slug) {
                slug = format!("{base}-{n}");
                n += 1;
            }
            let created = CollectionMeta {
                id: slug,
                name: clean_name,
                description: normalize_nfc(description.trim()),
            };
            meta.collections.push(created.clone());
            created
        };
        let bytes = layout::serialize_vault_meta(&meta)?;
        write_atomic(&self.vault_root.join(layout::VAULT_META_REL), &bytes, None)?;
        self.regenerate_index_unlocked()?;
        self.cache_db
            .emit_ui_change("collection", &result.id, false)?;
        Ok(result)
    }

    /// Remove a managed collection definition from `.memivy/vault-meta.json` without deleting
    /// any wiki pages (per AGENTS.md invariant).
    pub fn delete_collection(&self, collection_id: &str) -> Result<()> {
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let mut meta = self.read_vault_meta()?;
        let before = meta.collections.len();
        meta.collections.retain(|c| c.id != collection_id);
        if meta.collections.len() == before {
            return Err(VaultError::Unavailable);
        }
        let bytes = layout::serialize_vault_meta(&meta)?;
        write_atomic(&self.vault_root.join(layout::VAULT_META_REL), &bytes, None)?;
        self.regenerate_index_unlocked()?;
        self.cache_db
            .emit_ui_change("collection", collection_id, false)?;
        Ok(())
    }

    // =========================================================================
    // Trash (`.trash/` for both `wiki/` pages and `raw/` notes)
    // =========================================================================

    pub fn list_trash(&self) -> Result<Vec<TrashItem>> {
        let trash_dir = self.vault_root.join(".trash");
        if !trash_dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut items = Vec::new();
        for entry in fs::read_dir(&trash_dir)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') || name.ends_with(".meta.json") {
                continue;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let sidecar_path = trash_dir.join(format!("{name}.meta.json"));
            let sidecar: Option<TrashSidecarMeta> = fs::read(&sidecar_path)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok());
            let snippet = if is_dataless(&meta) {
                String::new()
            } else {
                fs::read_to_string(&path)
                    .map(|s| cache::truncate_chars(frontmatter::split_frontmatter(&s).body, 160))
                    .unwrap_or_default()
            };
            let (kind, original_rel_path, id, title, trashed_at) = match sidecar {
                Some(sc) => (
                    sc.kind,
                    sc.original_rel_path,
                    sc.id,
                    sc.title,
                    sc.trashed_at,
                ),
                None => {
                    let is_raw = name.starts_with("raw-");
                    let stem = name.strip_suffix(".md").unwrap_or(&name).to_owned();
                    let ts = crate::fs_util::stat_signature(&meta).0 / 1_000_000;
                    (
                        if is_raw {
                            RecordKind::Raw
                        } else {
                            RecordKind::Wiki
                        },
                        if is_raw {
                            format!("raw/{name}")
                        } else {
                            format!("wiki/{name}")
                        },
                        stem.clone(),
                        stem,
                        ts,
                    )
                }
            };
            items.push(TrashItem {
                trash_name: name,
                kind,
                original_rel_path,
                id,
                title,
                snippet,
                trashed_at,
            });
        }
        items.sort_by(|a, b| {
            b.trashed_at
                .cmp(&a.trashed_at)
                .then(a.trash_name.cmp(&b.trash_name))
        });
        Ok(items)
    }

    /// Soft-delete a `wiki/` page to `.trash/` (preserving shared `raw/` originals).
    pub fn trash_wiki(&self, rel_path: &str, expected_sha256: Option<&str>) -> Result<OpReceipt> {
        let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
        if !norm.starts_with("wiki/") {
            return Err(VaultError::Invalid);
        }
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let abs = layout::safe_vault_join(&self.vault_root, &norm)?;
        let meta = fs::symlink_metadata(&abs).map_err(|_| VaultError::Unavailable)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(VaultError::Invalid);
        }
        if is_dataless(&meta) {
            return Err(VaultError::CloudFileUnavailable);
        }
        let bytes = fs::read(&abs)?;
        let sha = sha256_hex(&bytes);
        if let Some(exp) = expected_sha256
            && sha != exp
        {
            return Err(VaultError::Conflict);
        }
        let text = String::from_utf8_lossy(&bytes);
        let parsed = frontmatter::parse_wiki_doc(&norm, &text, &Local::now().to_rfc3339());
        if self
            .state_db
            .has_conflicting_draft(&norm, Some(&parsed.frontmatter.id), None)?
        {
            return Err(VaultError::Conflict);
        }

        let trash_name = format!(
            "{}-{}-{}.md",
            Local::now().format("%Y%m%d-%H%M%S"),
            slugify_title(&parsed.frontmatter.title),
            layout::random_crockford(4)
        );
        let trash_rel = format!(".trash/{trash_name}");
        let sidecar_rel = format!(".trash/{trash_name}.meta.json");
        let sidecar = TrashSidecarMeta {
            kind: RecordKind::Wiki,
            original_rel_path: norm.clone(),
            id: parsed.frontmatter.id.clone(),
            title: parsed.frontmatter.title.clone(),
            trashed_at: state_db::now_ms(),
        };
        let sidecar_bytes = serde_json::to_vec_pretty(&sidecar).map_err(|_| VaultError::Invalid)?;
        let before_meta = PageMetaSnapshot {
            title: parsed.frontmatter.title.clone(),
            collections: parsed.frontmatter.collections,
            pinned: parsed.frontmatter.pinned,
            summary: parsed.frontmatter.summary,
        };
        let req_id = Uuid::new_v4().to_string();
        let fp = sha256_bytes(format!("trash:{norm}:{sha}").as_bytes()).to_vec();

        let receipt = history::commit_2pc(
            &self.vault_root,
            &self.state_db,
            &self.blobs,
            history::CommitPlan {
                request_id: req_id,
                fingerprint: fp,
                batch_id: None,
                turn_id: None,
                actor: OpActor::User,
                action: OpAction::Trash,
                summary: format!("Moved '{}' to Trash", parsed.frontmatter.title),
                raw_ids: Vec::new(),
                consume_draft_key: None,
                clear_compile_error_raw_ids: Vec::new(),
                mark_undone_op_id: None,
                files: vec![
                    history::PreparedFileWrite {
                        rel_path: norm.clone(),
                        record_kind: Some(RecordKind::Wiki),
                        record_id: Some(parsed.frontmatter.id),
                        op_kind: ChangeOpKind::Trash,
                        before_bytes: Some(bytes.clone()),
                        after_bytes: None,
                        before_meta: Some(before_meta),
                        after_meta: None,
                        internal_meta: false,
                    },
                    history::PreparedFileWrite {
                        rel_path: trash_rel,
                        record_kind: None,
                        record_id: None,
                        op_kind: ChangeOpKind::Trash,
                        before_bytes: None,
                        after_bytes: Some(bytes),
                        before_meta: None,
                        after_meta: None,
                        internal_meta: true,
                    },
                    history::PreparedFileWrite {
                        rel_path: sidecar_rel,
                        record_kind: None,
                        record_id: None,
                        op_kind: ChangeOpKind::MetaOnly,
                        before_bytes: None,
                        after_bytes: Some(sidecar_bytes),
                        before_meta: None,
                        after_meta: None,
                        internal_meta: true,
                    },
                ],
            },
        )?;

        self.cache_db
            .upsert_wiki_file_now(&self.vault_root, &norm)?;
        self.regenerate_index_unlocked()?;
        self.cache_db.emit_ui_change("trash", &trash_name, false)?;
        Ok(receipt)
    }

    /// Soft-delete a `raw/` entry to `.trash/`.
    /// Per Final Canonical Contract #13 item 5: allowed even for `compiled` raws when
    /// `confirm_compiled == true`, leaving referencing `wiki/` pages to render
    /// `"Source unavailable"` cleanly so accidental secrets can always be erased!
    pub fn trash_raw(&self, raw_id: &str, confirm_compiled: bool) -> Result<OpReceipt> {
        let raw_rel = self
            .cache_db
            .resolve_raw_path_by_id(raw_id)?
            .ok_or(VaultError::Unavailable)?;
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;

        let refs = self.cache_db.wiki_paths_referencing_raw(&raw_rel)?;
        if !refs.is_empty() && !confirm_compiled {
            return Err(VaultError::CompiledRawRequiresConfirmation);
        }

        let abs = layout::safe_vault_join(&self.vault_root, &raw_rel)?;
        let meta = fs::symlink_metadata(&abs).map_err(|_| VaultError::Unavailable)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(VaultError::Invalid);
        }
        if is_dataless(&meta) {
            return Err(VaultError::CloudFileUnavailable);
        }
        let bytes = fs::read(&abs)?;
        let sha = sha256_hex(&bytes);
        let text = String::from_utf8_lossy(&bytes);
        let parsed = frontmatter::parse_raw_doc(&raw_rel, &text, &Local::now().to_rfc3339());
        let title = parsed
            .frontmatter
            .title
            .clone()
            .unwrap_or_else(|| raw_id.to_owned());

        let trash_name = format!("raw-{raw_id}-{}.md", layout::random_crockford(4));
        let trash_rel = format!(".trash/{trash_name}");
        let sidecar_rel = format!(".trash/{trash_name}.meta.json");
        let sidecar = TrashSidecarMeta {
            kind: RecordKind::Raw,
            original_rel_path: raw_rel.clone(),
            id: raw_id.to_owned(),
            title: title.clone(),
            trashed_at: state_db::now_ms(),
        };
        let sidecar_bytes = serde_json::to_vec_pretty(&sidecar).map_err(|_| VaultError::Invalid)?;

        let req_id = Uuid::new_v4().to_string();
        let fp = sha256_bytes(format!("trash-raw:{raw_rel}:{sha}").as_bytes()).to_vec();

        let receipt = history::commit_2pc(
            &self.vault_root,
            &self.state_db,
            &self.blobs,
            history::CommitPlan {
                request_id: req_id,
                fingerprint: fp,
                batch_id: None,
                turn_id: None,
                actor: OpActor::User,
                action: OpAction::Trash,
                summary: format!("Moved original '{title}' to Trash"),
                raw_ids: vec![raw_id.to_owned()],
                consume_draft_key: None,
                clear_compile_error_raw_ids: vec![raw_id.to_owned()],
                mark_undone_op_id: None,
                files: vec![
                    history::PreparedFileWrite {
                        rel_path: raw_rel.clone(),
                        record_kind: Some(RecordKind::Raw),
                        record_id: Some(raw_id.to_owned()),
                        op_kind: ChangeOpKind::Trash,
                        before_bytes: Some(bytes.clone()),
                        after_bytes: None,
                        before_meta: None,
                        after_meta: None,
                        internal_meta: false,
                    },
                    history::PreparedFileWrite {
                        rel_path: trash_rel,
                        record_kind: None,
                        record_id: None,
                        op_kind: ChangeOpKind::Trash,
                        before_bytes: None,
                        after_bytes: Some(bytes),
                        before_meta: None,
                        after_meta: None,
                        internal_meta: true,
                    },
                    history::PreparedFileWrite {
                        rel_path: sidecar_rel,
                        record_kind: None,
                        record_id: None,
                        op_kind: ChangeOpKind::MetaOnly,
                        before_bytes: None,
                        after_bytes: Some(sidecar_bytes),
                        before_meta: None,
                        after_meta: None,
                        internal_meta: true,
                    },
                ],
            },
        )?;

        self.cache_db
            .upsert_raw_file_now(&self.vault_root, &raw_rel)?;
        self.cache_db.emit_ui_change("inbox", raw_id, false)?;
        self.cache_db.emit_ui_change("trash", &trash_name, false)?;
        for wiki_path in &refs {
            self.cache_db.emit_ui_change("wiki", wiki_path, false)?;
        }
        Ok(receipt)
    }

    /// Restore an item from `.trash/` cleanly (avoiding case-insensitive path collisions).
    pub fn restore_trash(&self, trash_name: &str) -> Result<RecordKey> {
        if trash_name.contains(['/', '\\']) || trash_name.starts_with('.') {
            return Err(VaultError::Invalid);
        }
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let trash_rel = format!(".trash/{trash_name}");
        let sidecar_rel = format!(".trash/{trash_name}.meta.json");
        let trash_abs = layout::safe_vault_join(&self.vault_root, &trash_rel)?;
        let sidecar_abs = layout::safe_vault_join(&self.vault_root, &sidecar_rel)?;
        if !trash_abs.is_file() {
            return Err(VaultError::Unavailable);
        }
        let bytes = fs::read(&trash_abs)?;
        let sidecar: Option<TrashSidecarMeta> = fs::read(&sidecar_abs)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());

        let (kind, target_rel, record_id) = match sidecar {
            Some(sc) => {
                let mut rel =
                    normalize_rel_path(&sc.original_rel_path).map_err(|_| VaultError::Invalid)?;
                let target_exists = layout::safe_vault_join(&self.vault_root, &rel)?.exists();
                if target_exists {
                    match sc.kind {
                        RecordKind::Wiki => {
                            let keys = self.cache_db.all_wiki_norm_keys()?;
                            rel = layout::allocate_wiki_rel_path(
                                &self.vault_root,
                                &keys,
                                &format!("{}-restored", sc.title),
                            );
                        }
                        RecordKind::Raw => {
                            return Err(VaultError::DestinationExists);
                        }
                    }
                }
                (sc.kind, rel, sc.id)
            }
            None => {
                let keys = self.cache_db.all_wiki_norm_keys()?;
                let stem = trash_name.strip_suffix(".md").unwrap_or(trash_name);
                let rel = layout::allocate_wiki_rel_path(&self.vault_root, &keys, stem);
                (RecordKind::Wiki, rel, stem.to_owned())
            }
        };

        let target_abs = layout::safe_vault_join(&self.vault_root, &target_rel)?;
        write_atomic(&target_abs, &bytes, None)?;
        let _ = fs::remove_file(&trash_abs);
        let _ = fs::remove_file(&sidecar_abs);

        match kind {
            RecordKind::Wiki => {
                self.cache_db
                    .upsert_wiki_file_now(&self.vault_root, &target_rel)?;
                self.regenerate_index_unlocked()?;
            }
            RecordKind::Raw => {
                self.cache_db
                    .upsert_raw_file_now(&self.vault_root, &target_rel)?;
                self.cache_db.emit_ui_change("inbox", &record_id, false)?;
            }
        }
        self.cache_db.emit_ui_change("trash", trash_name, false)?;

        Ok(RecordKey {
            kind,
            id: record_id,
            rel_path: target_rel,
        })
    }

    /// Permanently erase a single `.trash/` item and purge its exclusively-referenced blobs.
    pub fn purge_trash_item(&self, trash_name: &str) -> Result<()> {
        if trash_name.contains(['/', '\\']) || trash_name.starts_with('.') {
            return Err(VaultError::Invalid);
        }
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let trash_abs = layout::safe_vault_join(&self.vault_root, &format!(".trash/{trash_name}"))?;
        let sidecar_abs =
            layout::safe_vault_join(&self.vault_root, &format!(".trash/{trash_name}.meta.json"))?;
        if !trash_abs.exists() {
            return Err(VaultError::Unavailable);
        }
        let erased_paths: Vec<String> = fs::read(&sidecar_abs)
            .ok()
            .and_then(|b| serde_json::from_slice::<TrashSidecarMeta>(&b).ok())
            .map(|sc| vec![sc.original_rel_path])
            .unwrap_or_default();
        let _ = fs::remove_file(&trash_abs);
        let _ = fs::remove_file(&sidecar_abs);

        let active_paths = self.cache_db.all_active_rel_paths()?;
        let surviving = self.cache_db.all_active_content_hashes()?;
        history::purge_erased_paths_blobs(
            &self.state_db,
            &self.blobs,
            &erased_paths,
            &active_paths,
            &surviving,
        )?;
        self.cache_db.emit_ui_change("trash", trash_name, false)?;
        Ok(())
    }

    /// Permanently empty `.trash/` and purge exclusively-referenced history blobs (`secure_delete`).
    pub fn empty_trash(&self) -> Result<usize> {
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let trash_dir = self.vault_root.join(".trash");
        if !trash_dir.is_dir() {
            return Ok(0);
        }
        let mut erased_paths = Vec::new();
        let mut count = 0usize;
        for entry in fs::read_dir(&trash_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_symlink() || !path.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.ends_with(".meta.json") {
                if let Ok(bytes) = fs::read(&path)
                    && let Ok(sc) = serde_json::from_slice::<TrashSidecarMeta>(&bytes)
                {
                    erased_paths.push(sc.original_rel_path);
                }
                let _ = fs::remove_file(&path);
            } else if !name.starts_with('.') {
                let _ = fs::remove_file(&path);
                count += 1;
            }
        }
        let active_paths = self.cache_db.all_active_rel_paths()?;
        let surviving = self.cache_db.all_active_content_hashes()?;
        history::purge_erased_paths_blobs(
            &self.state_db,
            &self.blobs,
            &erased_paths,
            &active_paths,
            &surviving,
        )?;
        self.cache_db.emit_ui_change("trash", "*", false)?;
        Ok(count)
    }

    // =========================================================================
    // Read, Search, Index, Related, Sync & Watcher APIs
    // =========================================================================

    pub fn read_index(&self) -> Result<String> {
        let abs = self.vault_root.join(layout::INDEX_REL);
        if let Ok(meta) = fs::symlink_metadata(&abs) {
            if is_dataless(&meta) {
                return Err(VaultError::CloudFileUnavailable);
            }
            return Ok(fs::read_to_string(&abs)?);
        }
        let entries = self.cache_db.index_page_entries()?;
        let meta = self.read_vault_meta()?;
        let generated = index_gen::generate_index(
            &entries,
            &meta.collections,
            index_gen::is_currently_two_level(&self.vault_root),
        );
        Ok(generated.root_content)
    }

    pub fn read_sub_index(&self, collection_id: &str) -> Result<String> {
        let rel = format!("{}/{collection_id}.md", layout::SUB_INDEX_DIR_REL);
        let abs = layout::safe_vault_join(&self.vault_root, &rel)?;
        let meta = fs::symlink_metadata(&abs).map_err(|_| VaultError::Unavailable)?;
        if is_dataless(&meta) {
            return Err(VaultError::CloudFileUnavailable);
        }
        Ok(fs::read_to_string(&abs)?)
    }

    pub fn read_wiki(&self, rel_path: &str) -> Result<WikiPageDetail> {
        let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
        let abs = layout::safe_vault_join(&self.vault_root, &norm)?;
        if is_path_evicted_in_icloud(&abs) {
            return Err(VaultError::CloudFileUnavailable);
        }
        self.cache_db
            .read_wiki_detail(&norm)?
            .ok_or(VaultError::Unavailable)
    }

    pub fn read_wiki_by_id(&self, page_id: &str) -> Result<WikiPageDetail> {
        let rel_path = self
            .cache_db
            .resolve_wiki_path_by_id(page_id)?
            .ok_or(VaultError::Unavailable)?;
        self.read_wiki(&rel_path)
    }

    pub fn read_raw(&self, raw_id: &str) -> Result<RawNoteDetail> {
        let errors = self.state_db.all_compile_errors()?;
        let detail = self
            .cache_db
            .read_raw_detail(raw_id, &errors)?
            .ok_or(VaultError::Unavailable)?;
        let abs = layout::safe_vault_join(&self.vault_root, &detail.record_key.rel_path)?;
        if is_path_evicted_in_icloud(&abs) {
            return Err(VaultError::CloudFileUnavailable);
        }
        Ok(detail)
    }

    pub fn list_wiki(&self, query: &WikiListQuery) -> Result<WikiListPage> {
        self.cache_db.list_wiki(query)
    }

    pub fn list_raw(&self, query: &RawListQuery) -> Result<RawListPage> {
        let errors = self.state_db.all_compile_errors()?;
        self.cache_db.list_raw(query, &errors)
    }

    pub fn search_fts(&self, req: &FtsSearchRequest) -> Result<FtsSearchResult> {
        let errors = self.state_db.all_compile_errors()?;
        self.cache_db.search_fts(req, Some(&errors), false)
    }

    /// MCP read-only sync helper: attempts a 150ms `write.lock` for incremental `cache.db`
    /// stat-sync (NEVER writes `index.md`!). Returns `Ok(sync_stale)` (`true` if lock was busy).
    pub fn sync_for_mcp_read(&self) -> Result<bool> {
        match locks::vault_write_lock(&self.vault_local_dir, MCP_READ_SYNC_LOCK_TIMEOUT) {
            Ok(_guard) => {
                self.cache_db.sync_from_disk(
                    &self.vault_root,
                    Some(&self.state_db),
                    Some(&self.blobs),
                    false,
                )?;
                Ok(false)
            }
            Err(VaultError::Busy) => Ok(true),
            Err(err) => Err(err),
        }
    }

    pub fn related_pages(&self, rel_path: &str, limit: usize) -> Result<Vec<RelatedPage>> {
        let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
        related::related_pages(&self.cache_db, &norm, limit)
    }

    pub fn activity_by_day(
        &self,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> Result<Vec<DayActivity>> {
        self.cache_db.activity_by_day(since_ms, until_ms)
    }

    pub fn library_changes(&self, cursor: Option<&ChangeCursor>) -> Result<LibraryChanges> {
        self.cache_db.library_changes(cursor)
    }

    pub fn vault_info(&self, model_cache_dir: Option<&Path>) -> Result<VaultInfo> {
        let errors = self.state_db.all_compile_errors()?;
        let (wiki_count, raw_count, pending_count) = self.cache_db.counts(&errors)?;
        let trash_count = self.list_trash()?.len();
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let (synced_folder_kind, tcc_protected) =
            layout::detect_folder_environment(&self.vault_root, &home);
        let legacy = migrate_legacy::detect_legacy_db_with_cache(
            &self.app_dir,
            model_cache_dir,
            !self.is_dev,
        );
        Ok(VaultInfo {
            path: self.vault_root.to_string_lossy().into_owned(),
            vault_id: self.vault_id.clone(),
            wiki_count,
            raw_count,
            pending_count,
            trash_count,
            last_lint_at: self.state_db.last_lint_at()?,
            auto_compile: self.state_db.auto_compile()?,
            synced_folder_kind: synced_folder_kind.into(),
            tcc_protected,
            legacy_db_status: legacy.status,
            legacy_counts: legacy.counts,
            obsolete_embedding_cache_bytes: legacy.obsolete_embedding_cache_bytes,
        })
    }

    /// Reconcile disk edits into `cache.db` (and regenerate `index.md` if metadata changed).
    pub fn sync_from_disk(&self) -> Result<SyncSummary> {
        let summary = self.sync_from_disk_internal(true)?;
        if summary.wiki_metadata_changed {
            self.regenerate_index_if_changed()?;
        }
        Ok(summary)
    }

    pub(crate) fn sync_from_disk_internal(
        &self,
        record_external_snapshots: bool,
    ) -> Result<SyncSummary> {
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        self.cache_db.sync_from_disk(
            &self.vault_root,
            Some(&self.state_db),
            Some(&self.blobs),
            record_external_snapshots,
        )
    }

    /// Regenerate `index.md` / `wiki/_index/*.md` deterministically ONLY if bytes differ.
    pub fn regenerate_index_if_changed(&self) -> Result<bool> {
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        self.regenerate_index_unlocked()
    }

    /// Force a complete rebuild of the disposable `cache.db` from disk.
    pub fn rebuild_cache(&self) -> Result<SyncSummary> {
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        self.cache_db
            .force_rebuild(&self.vault_root, Some(&self.state_db), Some(&self.blobs))
    }

    /// Start background macOS FSEvents watcher with 150ms cache debounce & 1.5s index debounce.
    pub fn start_watcher(
        &self,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> Result<VaultWatcher> {
        VaultWatcher::start(self.clone(), on_change)
    }

    // =========================================================================
    // Backup & Restore (Portable `.zip` Vault Snapshot)
    // =========================================================================

    pub fn export_backup_zip(
        &self,
        target_zip: &Path,
        allow_overwrite: bool,
    ) -> Result<VaultBackupInfo> {
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        backup::export_vault_zip(&self.vault_root, target_zip, allow_overwrite)
    }

    pub fn restore_backup_zip(&self, zip_path: &Path) -> Result<VaultRestoreResult> {
        let _mcp_gate = locks::mcp_root_lock(&self.app_dir, true)?;
        let _lock = locks::vault_write_lock(&self.vault_local_dir, VAULT_WRITE_LOCK_TIMEOUT)?;
        let res =
            backup::restore_vault_zip(&self.app_dir, &self.vault_root, &self.vault_id, zip_path)?;
        self.cache_db
            .force_rebuild(&self.vault_root, Some(&self.state_db), Some(&self.blobs))?;
        self.regenerate_index_unlocked()?;
        self.cache_db.emit_ui_change("vault", "*", false)?;
        Ok(res)
    }

    // =========================================================================
    // Internal Helpers
    // =========================================================================

    fn read_vault_meta(&self) -> Result<VaultMeta> {
        let meta_path = self.vault_root.join(layout::VAULT_META_REL);
        let bytes = fs::read(&meta_path)?;
        serde_json::from_slice(&bytes).map_err(|_| VaultError::Integrity)
    }

    fn regenerate_index_unlocked(&self) -> Result<bool> {
        // Avoid overwriting/shrinking a synced `index.md` if cold iCloud dataless placeholders
        // haven't had their frontmatter hydrated locally yet.
        if self.vault_root.join(layout::INDEX_REL).is_file()
            && self.cache_db.has_dataless_wiki_placeholders()?
        {
            return Ok(false);
        }
        let entries = self.cache_db.index_page_entries()?;
        let meta = self.read_vault_meta()?;
        let currently_two_level = index_gen::is_currently_two_level(&self.vault_root);
        let generated = index_gen::generate_index(&entries, &meta.collections, currently_two_level);
        index_gen::write_index_if_changed(&self.vault_root, &generated)
    }

    fn load_and_verify_wiki_for_cas(
        &self,
        norm_rel_path: &str,
        expected_sha256: &str,
        allow_draft_key: Option<&str>,
        reject_frontmatter_error: bool,
    ) -> Result<(Vec<u8>, frontmatter::ParsedWikiDoc)> {
        let abs = layout::safe_vault_join(&self.vault_root, norm_rel_path)?;
        if is_path_evicted_in_icloud(&abs) {
            return Err(VaultError::CloudFileUnavailable);
        }
        let meta = fs::symlink_metadata(&abs).map_err(|_| VaultError::Unavailable)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(VaultError::Invalid);
        }
        if is_dataless(&meta) {
            return Err(VaultError::CloudFileUnavailable);
        }
        let bytes = fs::read(&abs)?;
        let actual_sha = sha256_hex(&bytes);
        if actual_sha != expected_sha256 {
            return Err(VaultError::Conflict);
        }
        let text = String::from_utf8_lossy(&bytes);
        let parsed = frontmatter::parse_wiki_doc(norm_rel_path, &text, &Local::now().to_rfc3339());
        if reject_frontmatter_error && parsed.frontmatter_error {
            return Err(VaultError::Conflict);
        }
        if self.state_db.has_conflicting_draft(
            norm_rel_path,
            Some(&parsed.frontmatter.id),
            allow_draft_key,
        )? {
            return Err(VaultError::Conflict);
        }
        Ok((bytes, parsed))
    }

    fn any_source_imported(&self, sources: &[String]) -> Result<bool> {
        for src in sources {
            if self.cache_db.raw_is_imported(src)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn validate_raw_capture_request(req: &CaptureRawRequest) -> Result<()> {
    if req.text.trim().is_empty() || req.text.len() > MAX_NOTE_BYTES {
        return Err(VaultError::Invalid);
    }
    if req.source_app.trim().is_empty() || req.source_app.len() > 200 {
        return Err(VaultError::Invalid);
    }
    if req.project.as_ref().is_some_and(|s| s.len() > 200)
        || req.session_uri.as_ref().is_some_and(|s| s.len() > 2048)
        || req
            .title
            .as_ref()
            .is_some_and(|s| s.len() > MAX_TITLE_BYTES)
        || req
            .context
            .as_ref()
            .is_some_and(|s| s.len() > MAX_CONTEXT_BYTES)
    {
        return Err(VaultError::Invalid);
    }
    if let Some(ref rid) = req.request_id
        && Uuid::parse_str(rid).is_err()
    {
        return Err(VaultError::Invalid);
    }
    if let Some(ref fname) = req.file_name {
        validate_import_file_name(fname)?;
    }
    Ok(())
}

fn validate_import_file_name(file_name: &str) -> Result<()> {
    if file_name.trim().is_empty()
        || file_name.len() > 255
        || file_name.contains(['/', '\\'])
        || file_name.chars().any(char::is_control)
    {
        return Err(VaultError::Invalid);
    }
    let Some((stem, ext)) = file_name.rsplit_once('.') else {
        return Err(VaultError::Invalid);
    };
    if stem.trim().is_empty()
        || !(ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("txt"))
    {
        return Err(VaultError::Invalid);
    }
    Ok(())
}

fn validate_wiki_title_and_body(title: &str, body: &str) -> Result<()> {
    if title.trim().is_empty() || title.len() > MAX_TITLE_BYTES || body.len() > MAX_NOTE_BYTES {
        return Err(VaultError::Invalid);
    }
    Ok(())
}

fn normalize_collections(collections: &[String]) -> Vec<String> {
    collections
        .iter()
        .map(|s| normalize_nfc(s.trim()))
        .filter(|s| !s.is_empty())
        .collect()
}

fn normalize_and_dedup_sources(wiki_rel_path: &str, sources: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for s in sources {
        if let Some(norm) = frontmatter::normalize_source_ref(wiki_rel_path, s)
            && !out.contains(&norm)
        {
            out.push(norm);
        }
    }
    out.sort();
    out
}

fn merge_sources(existing: &mut Vec<String>, wiki_rel_path: &str, additions: &[String]) {
    for add in additions {
        if let Some(norm) = frontmatter::normalize_source_ref(wiki_rel_path, add)
            && !existing.contains(&norm)
        {
            existing.push(norm);
        }
    }
    existing.sort();
    existing.dedup();
}
