//! 100% disposable SQLite FTS5 search & metadata cache (`<app_dir>/vaults/<vault_id>/cache.db`).
//! Deleting `cache.db` loses ZERO user data; opening rebuilds it from disk automatically.
use super::{
    frontmatter,
    history::{BlobStore, record_external_snapshot},
    index_gen::IndexPageEntry,
    layout::{self, SUB_INDEX_DIR_REL},
    state_db::StateDb,
    types::*,
};
use crate::fs_util::{
    ensure_private_dir, is_dataless, is_ignored_fs_entry, norm_path_key, normalize_nfc,
    normalize_rel_path, sha256_hex, stat_signature,
};
use chrono::{DateTime, Local, TimeZone, Utc};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, params, types::Value,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use uuid::Uuid;

pub const CACHE_APPLICATION_ID: i64 = 0x4d564343; // MVCC
pub const CACHE_SCHEMA_VERSION: i64 = 1;
const MAX_EXTERNAL_FILE_BYTES: u64 = 1024 * 1024; // 1 MiB read cap for external drops
const MAX_FTS_INDEX_BYTES: usize = 256 * 1024; // 256 KiB FTS index cap per file
const UI_CHANGES_BOUND: i64 = 8192;

const CACHE_SCHEMA_SQL: &str = r#"
CREATE TABLE cache_meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE wiki_pages (
    rel_path TEXT PRIMARY KEY NOT NULL,
    norm_path_key TEXT NOT NULL UNIQUE,
    page_id TEXT NOT NULL,
    title TEXT NOT NULL,
    summary TEXT NOT NULL,
    body TEXT NOT NULL,
    collections_json TEXT NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0 CHECK(pinned IN (0,1)),
    has_imported INTEGER NOT NULL DEFAULT 0 CHECK(has_imported IN (0,1)),
    frontmatter_error INTEGER NOT NULL DEFAULT 0 CHECK(frontmatter_error IN (0,1)),
    duplicate_id_conflict INTEGER NOT NULL DEFAULT 0 CHECK(duplicate_id_conflict IN (0,1)),
    evicted_in_icloud INTEGER NOT NULL DEFAULT 0 CHECK(evicted_in_icloud IN (0,1)),
    content_sha256 TEXT NOT NULL,
    mtime_ns INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE INDEX wiki_pages_by_id ON wiki_pages(page_id);
CREATE INDEX wiki_pages_by_updated ON wiki_pages(updated_at DESC, rel_path);

CREATE TABLE wiki_collections (
    rel_path TEXT NOT NULL REFERENCES wiki_pages(rel_path) ON DELETE CASCADE,
    collection_id TEXT NOT NULL,
    source TEXT NOT NULL CHECK(source IN ('frontmatter','folder')),
    PRIMARY KEY(rel_path, collection_id)
) STRICT;

CREATE INDEX wiki_collections_by_col ON wiki_collections(collection_id, rel_path);

CREATE TABLE wiki_sources (
    wiki_rel_path TEXT NOT NULL REFERENCES wiki_pages(rel_path) ON DELETE CASCADE,
    raw_rel_path TEXT NOT NULL,
    PRIMARY KEY(wiki_rel_path, raw_rel_path)
) STRICT;

CREATE INDEX wiki_sources_by_raw ON wiki_sources(raw_rel_path, wiki_rel_path);

CREATE TABLE wiki_links (
    from_rel_path TEXT NOT NULL REFERENCES wiki_pages(rel_path) ON DELETE CASCADE,
    to_rel_path TEXT NOT NULL,
    PRIMARY KEY(from_rel_path, to_rel_path)
) STRICT;

CREATE INDEX wiki_links_by_to ON wiki_links(to_rel_path, from_rel_path);

CREATE TABLE raw_files (
    rel_path TEXT PRIMARY KEY NOT NULL,
    norm_path_key TEXT NOT NULL UNIQUE,
    raw_id TEXT NOT NULL UNIQUE,
    request_id TEXT,
    origin TEXT NOT NULL,
    source_app TEXT NOT NULL,
    authorship TEXT NOT NULL,
    project TEXT,
    session_uri TEXT,
    file_name TEXT,
    title TEXT,
    context TEXT,
    body TEXT NOT NULL,
    content_sha256 TEXT NOT NULL,
    body_sha256 TEXT NOT NULL,
    evicted_in_icloud INTEGER NOT NULL DEFAULT 0 CHECK(evicted_in_icloud IN (0,1)),
    mtime_ns INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX raw_files_request_id ON raw_files(request_id) WHERE request_id IS NOT NULL;
CREATE INDEX raw_files_body_sha ON raw_files(body_sha256);
CREATE INDEX raw_files_created ON raw_files(created_at DESC, rel_path);

CREATE TABLE raw_overrides (
    raw_rel_path TEXT PRIMARY KEY NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('raw_only','undone')),
    reason TEXT NOT NULL,
    undone_op_id TEXT,
    updated_at TEXT NOT NULL
) STRICT;

CREATE VIRTUAL TABLE wiki_fts USING fts5(
    rel_path UNINDEXED,
    title,
    summary,
    body,
    collections,
    tokenize='trigram'
);

CREATE VIRTUAL TABLE raw_fts USING fts5(
    rel_path UNINDEXED,
    title,
    context,
    body,
    origin_meta,
    tokenize='trigram'
);

CREATE TABLE ui_changes (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    domain TEXT NOT NULL,
    entity TEXT NOT NULL,
    external INTEGER NOT NULL DEFAULT 0 CHECK(external IN (0,1))
) STRICT;

INSERT INTO wiki_fts(wiki_fts, rank) VALUES ('secure-delete', 1);
INSERT INTO raw_fts(raw_fts, rank) VALUES ('secure-delete', 1);
"#;

/// Disposable cache handle at `<app_dir>/vaults/<vault_id>/cache.db`.
#[derive(Clone, Debug)]
pub struct CacheDb {
    path: PathBuf,
    vault_id: String,
}

impl CacheDb {
    /// Open or recreate `cache.db`. Returns `(cache, needs_full_rebuild)`.
    pub fn open_or_recreate(vault_local_dir: &Path, vault_id: &str) -> Result<(Self, bool)> {
        ensure_private_dir(vault_local_dir)?;
        let path = vault_local_dir.join("cache.db");
        if Self::is_healthy(&path, vault_id) {
            return Ok((
                Self {
                    path,
                    vault_id: vault_id.to_owned(),
                },
                false,
            ));
        }
        Self::recreate_files(&path, vault_id)?;
        Ok((
            Self {
                path,
                vault_id: vault_id.to_owned(),
            },
            true,
        ))
    }

    fn is_healthy(path: &Path, vault_id: &str) -> bool {
        if !path.is_file() {
            return false;
        }
        let Ok(db) = open_cache_connection(path) else {
            return false;
        };
        let app: i64 = db
            .pragma_query_value(None, "application_id", |r| r.get(0))
            .unwrap_or(0);
        let ver: i64 = db
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap_or(0);
        if app != CACHE_APPLICATION_ID || ver != CACHE_SCHEMA_VERSION {
            return false;
        }
        let stored_id: Option<String> = db
            .query_row(
                "SELECT value FROM cache_meta WHERE key='vault_id'",
                [],
                |r| r.get(0),
            )
            .ok();
        stored_id.as_deref() == Some(vault_id)
    }

    fn recreate_files(path: &Path, vault_id: &str) -> Result<()> {
        for suffix in ["", "-wal", "-shm"] {
            let p = PathBuf::from(format!("{}{suffix}", path.display()));
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        let _ = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path);
        let mut db = open_cache_connection(path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(CACHE_SCHEMA_SQL)?;
        let epoch = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO cache_meta(key,value) VALUES('vault_id',?1)",
            [vault_id],
        )?;
        tx.execute(
            "INSERT INTO cache_meta(key,value) VALUES('epoch',?1)",
            [&epoch],
        )?;
        tx.pragma_update(None, "application_id", CACHE_APPLICATION_ID)?;
        tx.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    pub fn force_rebuild(
        &self,
        vault_root: &Path,
        state_db: Option<&StateDb>,
        blobs: Option<&BlobStore>,
    ) -> Result<SyncSummary> {
        Self::recreate_files(&self.path, &self.vault_id)?;
        self.sync_from_disk(vault_root, state_db, blobs, false)
    }

    pub fn connect(&self) -> Result<Connection> {
        let db = open_cache_connection(&self.path)?;
        let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let ver: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if app != CACHE_APPLICATION_ID || ver != CACHE_SCHEMA_VERSION {
            return Err(VaultError::Schema);
        }
        Ok(db)
    }

    pub fn emit_ui_change(&self, domain: &str, entity: &str, external: bool) -> Result<()> {
        let db = self.connect()?;
        insert_ui_change(&db, domain, entity, external)?;
        Ok(())
    }

    /// Read the current `(epoch, max_seq)` of `ui_changes` so `VaultWatcher` can detect
    /// cross-process writes (e.g. `memivy-mcp` capturing a raw note and indexing `cache.db`
    /// before the FSEvent arrives in the desktop app).
    pub fn latest_ui_change_seq(&self) -> Result<(String, i64)> {
        let db = self.connect()?;
        let epoch: String =
            db.query_row("SELECT value FROM cache_meta WHERE key='epoch'", [], |r| {
                r.get(0)
            })?;
        let last: i64 = db.query_row("SELECT COALESCE(MAX(seq),0) FROM ui_changes", [], |r| {
            r.get(0)
        })?;
        Ok((epoch, last))
    }

    /// Stat-first incremental reconciliation of `raw/`, `wiki/`, and `.memivy/raw-overrides.json`.
    /// Checks `SF_DATALESS` before every `fs::read()` and suppresses unchanged hashes so
    /// FSEvents never loops.
    pub fn sync_from_disk(
        &self,
        vault_root: &Path,
        state_db: Option<&StateDb>,
        blobs: Option<&BlobStore>,
        record_external_snapshots: bool,
    ) -> Result<SyncSummary> {
        let mut summary = SyncSummary {
            scanned_wiki: 0,
            scanned_raw: 0,
            changed_wiki: 0,
            changed_raw: 0,
            removed: 0,
            dataless_skipped: 0,
            wiki_metadata_changed: false,
            changed_meta: false,
        };

        // Read existing cached stat & hash maps for fast comparison.
        let (cached_wiki, cached_raw): (
            HashMap<String, CachedWikiRow>,
            HashMap<String, CachedRawRow>,
        ) = {
            let db = self.connect()?;
            let mut w_map = HashMap::new();
            let mut stmt = db.prepare(
                "SELECT rel_path, page_id, title, summary, collections_json, pinned, content_sha256, mtime_ns, size_bytes, evicted_in_icloud
                 FROM wiki_pages",
            )?;
            for row in stmt.query_map([], |r| {
                Ok(CachedWikiRow {
                    rel_path: r.get(0)?,
                    page_id: r.get(1)?,
                    title: r.get(2)?,
                    summary: r.get(3)?,
                    collections_json: r.get(4)?,
                    pinned: r.get::<_, i64>(5)? != 0,
                    content_sha256: r.get(6)?,
                    mtime_ns: r.get(7)?,
                    size_bytes: r.get(8)?,
                    evicted_in_icloud: r.get::<_, i64>(9)? != 0,
                })
            })? {
                let row = row?;
                w_map.insert(row.rel_path.clone(), row);
            }

            let mut r_map = HashMap::new();
            let mut rstmt = db.prepare(
                "SELECT rel_path, content_sha256, mtime_ns, size_bytes, evicted_in_icloud FROM raw_files",
            )?;
            for row in rstmt.query_map([], |r| {
                Ok(CachedRawRow {
                    rel_path: r.get(0)?,
                    content_sha256: r.get(1)?,
                    mtime_ns: r.get(2)?,
                    size_bytes: r.get(3)?,
                    evicted_in_icloud: r.get::<_, i64>(4)? != 0,
                })
            })? {
                let row = row?;
                r_map.insert(row.rel_path.clone(), row);
            }
            (w_map, r_map)
        };

        // 1. Walk `raw/` and `wiki/` collecting non-symlink regular files.
        let disk_raws = walk_vault_files(vault_root, "raw", false)?;
        let disk_wikis = walk_vault_files(vault_root, "wiki", true)?;

        let overrides = layout::load_raw_overrides(vault_root).unwrap_or_default();
        let vault_meta_sha = fs::read(vault_root.join(layout::VAULT_META_REL))
            .ok()
            .map(|b| sha256_hex(&b));
        let raw_overrides_sha = fs::read(vault_root.join(layout::RAW_OVERRIDES_REL))
            .ok()
            .map(|b| sha256_hex(&b));

        let mut raw_upserts = Vec::new();
        let mut raw_stat_updates = Vec::new();
        let mut raw_dataless_marks = Vec::new();
        let mut raw_dataless_placeholders: Vec<(String, i64, i64)> = Vec::new();
        let mut seen_raws = HashSet::new();

        for item in disk_raws {
            let (rel_path, abs_path, meta, icloud_stub) =
                (item.rel_path, item.abs_path, item.meta, item.icloud_stub);
            summary.scanned_raw += 1;
            seen_raws.insert(rel_path.clone());
            if icloud_stub || is_dataless(&meta) {
                summary.dataless_skipped += 1;
                if cached_raw.contains_key(&rel_path) {
                    raw_dataless_marks.push(rel_path);
                } else {
                    let (mtime_ns, size_bytes) = stat_signature(&meta);
                    raw_dataless_placeholders.push((rel_path, mtime_ns, size_bytes));
                }
                continue;
            }
            let (mtime_ns, size_bytes) = stat_signature(&meta);
            if let Some(prev) = cached_raw.get(&rel_path)
                && !prev.evicted_in_icloud
                && prev.mtime_ns == mtime_ns
                && prev.size_bytes == size_bytes
            {
                continue;
            }
            if meta.len() > MAX_EXTERNAL_FILE_BYTES {
                continue;
            }
            let bytes = match fs::read(&abs_path) {
                Ok(b) => b,
                Err(_) => continue,
            };
            let content_sha256 = sha256_hex(&bytes);
            if let Some(prev) = cached_raw.get(&rel_path)
                && prev.content_sha256 == content_sha256
            {
                raw_stat_updates.push((rel_path, mtime_ns, size_bytes));
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let fallback_ts = mtime_to_rfc3339(mtime_ns);
            let parsed = frontmatter::parse_raw_doc(&rel_path, &text, &fallback_ts);
            let created_ms =
                parse_rfc3339_ms(&parsed.frontmatter.created_at).unwrap_or(mtime_ns / 1_000_000);
            let body_sha256 = sha256_hex(parsed.body.trim_end_matches(['\r', '\n']).as_bytes());
            raw_upserts.push(RawUpsert {
                rel_path,
                parsed,
                content_sha256,
                body_sha256,
                mtime_ns,
                size_bytes,
                created_at: created_ms,
            });
            summary.changed_raw += 1;
        }

        let mut wiki_upserts = Vec::new();
        let mut wiki_stat_updates = Vec::new();
        let mut wiki_dataless_marks = Vec::new();
        let mut wiki_dataless_placeholders: Vec<(String, i64, i64)> = Vec::new();
        let mut seen_wikis = HashSet::new();
        let mut external_snapshots = Vec::new();

        for item in disk_wikis {
            let (rel_path, abs_path, meta, icloud_stub) =
                (item.rel_path, item.abs_path, item.meta, item.icloud_stub);
            summary.scanned_wiki += 1;
            seen_wikis.insert(rel_path.clone());
            if icloud_stub || is_dataless(&meta) {
                summary.dataless_skipped += 1;
                if cached_wiki.contains_key(&rel_path) {
                    wiki_dataless_marks.push(rel_path);
                } else {
                    let (mtime_ns, size_bytes) = stat_signature(&meta);
                    wiki_dataless_placeholders.push((rel_path, mtime_ns, size_bytes));
                }
                continue;
            }
            let (mtime_ns, size_bytes) = stat_signature(&meta);
            if let Some(prev) = cached_wiki.get(&rel_path)
                && !prev.evicted_in_icloud
                && prev.mtime_ns == mtime_ns
                && prev.size_bytes == size_bytes
            {
                continue;
            }
            if meta.len() > MAX_EXTERNAL_FILE_BYTES {
                continue;
            }
            let bytes = match fs::read(&abs_path) {
                Ok(b) => b,
                Err(_) => continue,
            };
            let content_sha256 = sha256_hex(&bytes);
            if let Some(prev) = cached_wiki.get(&rel_path)
                && prev.content_sha256 == content_sha256
            {
                wiki_stat_updates.push((rel_path, mtime_ns, size_bytes));
                continue;
            }

            let text = String::from_utf8_lossy(&bytes);
            let fallback_ts = mtime_to_rfc3339(mtime_ns);
            let parsed = frontmatter::parse_wiki_doc(&rel_path, &text, &fallback_ts);
            let updated_ms =
                parse_rfc3339_ms(&parsed.frontmatter.updated_at).unwrap_or(mtime_ns / 1_000_000);
            let created_ms = parsed
                .frontmatter
                .created_at
                .as_deref()
                .and_then(parse_rfc3339_ms)
                .unwrap_or(updated_ms);

            // Detect folder-derived collection if user placed file in `wiki/<subfolder>/...`.
            let folder_col = folder_collection_from_wiki_path(&rel_path);

            let new_cols_json = serde_json::to_string(&parsed.frontmatter.collections)
                .unwrap_or_else(|_| "[]".into());
            let meta_changed = match cached_wiki.get(&rel_path) {
                None => true,
                Some(prev) => {
                    prev.title != parsed.frontmatter.title
                        || prev.summary != parsed.frontmatter.summary
                        || prev.collections_json != new_cols_json
                        || prev.pinned != parsed.frontmatter.pinned
                }
            };
            if meta_changed {
                summary.wiki_metadata_changed = true;
            }

            if record_external_snapshots && let Some(prev) = cached_wiki.get(&rel_path) {
                let prev_cols: Vec<String> =
                    serde_json::from_str(&prev.collections_json).unwrap_or_default();
                external_snapshots.push(super::history::ExternalSnapshotInput {
                    rel_path: rel_path.clone(),
                    page_id: parsed.frontmatter.id.clone(),
                    before_sha256: Some(prev.content_sha256.clone()),
                    after_bytes: bytes.clone(),
                    before_meta: Some(PageMetaSnapshot {
                        title: prev.title.clone(),
                        collections: prev_cols,
                        pinned: prev.pinned,
                        summary: prev.summary.clone(),
                    }),
                    after_meta: Some(PageMetaSnapshot {
                        title: parsed.frontmatter.title.clone(),
                        collections: parsed.frontmatter.collections.clone(),
                        pinned: parsed.frontmatter.pinned,
                        summary: parsed.frontmatter.summary.clone(),
                    }),
                });
            }

            wiki_upserts.push(WikiUpsert {
                rel_path,
                parsed,
                folder_col,
                content_sha256,
                mtime_ns,
                size_bytes,
                created_at: created_ms,
                updated_at: updated_ms,
            });
            summary.changed_wiki += 1;
        }

        // Check vanished files: if legacy `.<name>.icloud` stub exists, mark evicted instead of deleting!
        let mut removed_raws = Vec::new();
        for rel in cached_raw.keys() {
            if !seen_raws.contains(rel) {
                let abs = vault_root.join(rel);
                if crate::fs_util::has_icloud_stub(&abs) {
                    raw_dataless_marks.push(rel.clone());
                    summary.dataless_skipped += 1;
                } else {
                    removed_raws.push(rel.clone());
                    summary.removed += 1;
                }
            }
        }
        let mut removed_wikis = Vec::new();
        for rel in cached_wiki.keys() {
            if !seen_wikis.contains(rel) {
                let abs = vault_root.join(rel);
                if crate::fs_util::has_icloud_stub(&abs) {
                    wiki_dataless_marks.push(rel.clone());
                    summary.dataless_skipped += 1;
                } else {
                    removed_wikis.push(rel.clone());
                    summary.removed += 1;
                    summary.wiki_metadata_changed = true;
                }
            }
        }

        // Record external snapshots into state.db + history/objects/ before cache tx.
        if let (Some(sdb), Some(bs)) = (state_db, blobs) {
            for snap in external_snapshots {
                let _ = record_external_snapshot(sdb, bs, &snap);
            }
        }

        // Apply all updates atomically in one `cache.db` transaction.
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // Detect external changes to `.memivy/vault-meta.json` and `.memivy/raw-overrides.json`.
        let prev_vm_sha: Option<String> = tx
            .query_row(
                "SELECT value FROM cache_meta WHERE key='vault_meta_sha256'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(ref cur_vm) = vault_meta_sha
            && prev_vm_sha.as_deref() != Some(cur_vm.as_str())
        {
            tx.execute(
                "INSERT INTO cache_meta(key,value) VALUES('vault_meta_sha256',?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [cur_vm],
            )?;
            if prev_vm_sha.is_some() {
                summary.changed_meta = true;
                summary.wiki_metadata_changed = true;
                insert_ui_change(&tx, "collection", "*", record_external_snapshots)?;
            }
        }
        let prev_ov_sha: Option<String> = tx
            .query_row(
                "SELECT value FROM cache_meta WHERE key='raw_overrides_sha256'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let cur_ov_marker = raw_overrides_sha.as_deref().unwrap_or("");
        if prev_ov_sha.as_deref() != Some(cur_ov_marker) {
            tx.execute(
                "INSERT INTO cache_meta(key,value) VALUES('raw_overrides_sha256',?1)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [cur_ov_marker],
            )?;
            if prev_ov_sha.is_some() {
                summary.changed_meta = true;
                insert_ui_change(&tx, "inbox", "*", record_external_snapshots)?;
            }
        }

        // Sync raw_overrides from `.memivy/raw-overrides.json`.
        tx.execute("DELETE FROM raw_overrides", [])?;
        for (raw_rel, entry) in &overrides.entries {
            tx.execute(
                "INSERT INTO raw_overrides(raw_rel_path, status, reason, undone_op_id, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![
                    raw_rel,
                    entry.status.as_str(),
                    entry.reason,
                    entry.undone_op_id,
                    entry.at
                ],
            )?;
        }

        for (rel, mtime_ns, size_bytes) in raw_stat_updates {
            tx.execute(
                "UPDATE raw_files SET mtime_ns=?1, size_bytes=?2, evicted_in_icloud=0 WHERE rel_path=?3",
                params![mtime_ns, size_bytes, rel],
            )?;
        }
        for rel in raw_dataless_marks {
            tx.execute(
                "UPDATE raw_files SET evicted_in_icloud=1 WHERE rel_path=?1",
                [&rel],
            )?;
        }
        for (rel, mtime_ns, size_bytes) in raw_dataless_placeholders {
            insert_dataless_raw_placeholder_tx(&tx, &rel, mtime_ns, size_bytes)?;
        }
        for rel in &removed_raws {
            tx.execute("DELETE FROM raw_fts WHERE rel_path=?1", [rel])?;
            tx.execute("DELETE FROM raw_files WHERE rel_path=?1", [rel])?;
            insert_ui_change(&tx, "raw", rel, record_external_snapshots)?;
        }
        for item in &raw_upserts {
            upsert_raw_tx(&tx, item)?;
            insert_ui_change(&tx, "raw", &item.rel_path, record_external_snapshots)?;
        }

        for (rel, mtime_ns, size_bytes) in wiki_stat_updates {
            tx.execute(
                "UPDATE wiki_pages SET mtime_ns=?1, size_bytes=?2, evicted_in_icloud=0 WHERE rel_path=?3",
                params![mtime_ns, size_bytes, rel],
            )?;
        }
        for rel in wiki_dataless_marks {
            tx.execute(
                "UPDATE wiki_pages SET evicted_in_icloud=1 WHERE rel_path=?1",
                [&rel],
            )?;
        }
        for (rel, mtime_ns, size_bytes) in wiki_dataless_placeholders {
            insert_dataless_wiki_placeholder_tx(&tx, &rel, mtime_ns, size_bytes)?;
        }
        for rel in &removed_wikis {
            tx.execute("DELETE FROM wiki_fts WHERE rel_path=?1", [rel])?;
            tx.execute("DELETE FROM wiki_pages WHERE rel_path=?1", [rel])?;
            insert_ui_change(&tx, "wiki", rel, record_external_snapshots)?;
        }
        for item in &wiki_upserts {
            upsert_wiki_tx(&tx, item)?;
            insert_ui_change(&tx, "wiki", &item.rel_path, record_external_snapshots)?;
        }

        // Recompute authoritative `has_imported` and `duplicate_id_conflict` across `wiki_pages`.
        recompute_derived_wiki_flags(&tx)?;

        tx.commit()?;
        Ok(summary)
    }

    /// Re-index a single wiki file immediately after an internal write (self-write suppression).
    pub fn upsert_wiki_file_now(&self, vault_root: &Path, rel_path: &str) -> Result<()> {
        let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
        let abs = vault_root.join(&norm);
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match fs::symlink_metadata(&abs) {
            Ok(meta) if meta.is_file() && !is_dataless(&meta) => {
                let (mtime_ns, size_bytes) = stat_signature(&meta);
                let bytes = fs::read(&abs)?;
                let content_sha256 = sha256_hex(&bytes);
                let text = String::from_utf8_lossy(&bytes);
                let fallback_ts = mtime_to_rfc3339(mtime_ns);
                let parsed = frontmatter::parse_wiki_doc(&norm, &text, &fallback_ts);
                let updated_ms = parse_rfc3339_ms(&parsed.frontmatter.updated_at)
                    .unwrap_or(mtime_ns / 1_000_000);
                let created_ms = parsed
                    .frontmatter
                    .created_at
                    .as_deref()
                    .and_then(parse_rfc3339_ms)
                    .unwrap_or(updated_ms);
                let folder_col = folder_collection_from_wiki_path(&norm);
                upsert_wiki_tx(
                    &tx,
                    &WikiUpsert {
                        rel_path: norm.clone(),
                        parsed,
                        folder_col,
                        content_sha256,
                        mtime_ns,
                        size_bytes,
                        created_at: created_ms,
                        updated_at: updated_ms,
                    },
                )?;
            }
            _ => {
                tx.execute("DELETE FROM wiki_fts WHERE rel_path=?1", [&norm])?;
                tx.execute("DELETE FROM wiki_pages WHERE rel_path=?1", [&norm])?;
            }
        }
        recompute_derived_wiki_flags(&tx)?;
        insert_ui_change(&tx, "wiki", &norm, false)?;
        tx.commit()?;
        Ok(())
    }

    /// Re-index a single raw file immediately after an internal write (self-write suppression).
    pub fn upsert_raw_file_now(&self, vault_root: &Path, rel_path: &str) -> Result<()> {
        let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
        let abs = vault_root.join(&norm);
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match fs::symlink_metadata(&abs) {
            Ok(meta) if meta.is_file() && !is_dataless(&meta) => {
                let (mtime_ns, size_bytes) = stat_signature(&meta);
                let bytes = fs::read(&abs)?;
                let content_sha256 = sha256_hex(&bytes);
                let text = String::from_utf8_lossy(&bytes);
                let fallback_ts = mtime_to_rfc3339(mtime_ns);
                let parsed = frontmatter::parse_raw_doc(&norm, &text, &fallback_ts);
                let created_ms = parse_rfc3339_ms(&parsed.frontmatter.created_at)
                    .unwrap_or(mtime_ns / 1_000_000);
                let body_sha256 = sha256_hex(parsed.body.trim_end_matches(['\r', '\n']).as_bytes());
                upsert_raw_tx(
                    &tx,
                    &RawUpsert {
                        rel_path: norm.clone(),
                        parsed,
                        content_sha256,
                        body_sha256,
                        mtime_ns,
                        size_bytes,
                        created_at: created_ms,
                    },
                )?;
            }
            _ => {
                tx.execute("DELETE FROM raw_fts WHERE rel_path=?1", [&norm])?;
                tx.execute("DELETE FROM raw_files WHERE rel_path=?1", [&norm])?;
            }
        }
        recompute_derived_wiki_flags(&tx)?;
        insert_ui_change(&tx, "raw", &norm, false)?;
        tx.commit()?;
        Ok(())
    }

    /// Refresh `raw_overrides` table from `.memivy/raw-overrides.json`.
    pub fn sync_raw_overrides_now(&self, vault_root: &Path) -> Result<()> {
        let overrides = layout::load_raw_overrides(vault_root)?;
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM raw_overrides", [])?;
        for (raw_rel, entry) in &overrides.entries {
            tx.execute(
                "INSERT INTO raw_overrides(raw_rel_path, status, reason, undone_op_id, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![
                    raw_rel,
                    entry.status.as_str(),
                    entry.reason,
                    entry.undone_op_id,
                    entry.at
                ],
            )?;
        }
        insert_ui_change(&tx, "inbox", "*", false)?;
        tx.commit()?;
        Ok(())
    }

    /// Load all active `IndexPageEntry` rows for deterministic `index.md` generation.
    pub fn index_page_entries(&self) -> Result<Vec<IndexPageEntry>> {
        let db = self.connect()?;
        let mut stmt = db.prepare(
            "SELECT rel_path, title, summary, collections_json, pinned, has_imported
             FROM wiki_pages ORDER BY rel_path ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let cols_json: String = r.get(3)?;
                let mut collections: Vec<String> =
                    serde_json::from_str(&cols_json).unwrap_or_default();
                collections.sort();
                collections.dedup();
                Ok(IndexPageEntry {
                    rel_path: r.get(0)?,
                    title: r.get(1)?,
                    summary: r.get(2)?,
                    collections,
                    pinned: r.get::<_, i64>(4)? != 0,
                    has_imported: r.get::<_, i64>(5)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Collect all normalized path keys currently indexed in `wiki_pages`.
    pub fn all_wiki_norm_keys(&self) -> Result<HashSet<String>> {
        let db = self.connect()?;
        let mut stmt = db.prepare("SELECT norm_path_key FROM wiki_pages")?;
        let keys = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(keys)
    }

    /// Collect all currently active content SHA-256 hashes (wiki + raw) for Trash GC safety.
    pub fn all_active_content_hashes(&self) -> Result<HashSet<String>> {
        let db = self.connect()?;
        let mut out = HashSet::new();
        for sql in [
            "SELECT content_sha256 FROM wiki_pages WHERE content_sha256 != ''",
            "SELECT content_sha256 FROM raw_files WHERE content_sha256 != ''",
        ] {
            let mut stmt = db.prepare(sql)?;
            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                out.insert(row?);
            }
        }
        Ok(out)
    }

    /// Collect all currently active `rel_path`s (wiki + raw) so Trash purge never prunes active history.
    pub fn all_active_rel_paths(&self) -> Result<HashSet<String>> {
        let db = self.connect()?;
        let mut out = HashSet::new();
        for sql in [
            "SELECT rel_path FROM wiki_pages",
            "SELECT rel_path FROM raw_files",
        ] {
            let mut stmt = db.prepare(sql)?;
            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                out.insert(row?);
            }
        }
        Ok(out)
    }

    /// Returns `true` if `wiki_pages` contains any cold dataless placeholder whose frontmatter
    /// has never been hydrated locally (prevents overwriting/shrinking synced `index.md`).
    pub fn has_dataless_wiki_placeholders(&self) -> Result<bool> {
        let db = self.connect()?;
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM wiki_pages WHERE evicted_in_icloud=1 AND content_sha256='')",
            [],
            |r| r.get(0),
        )?;
        Ok(exists)
    }

    /// Lookup existing raw capture by `request_id` for idempotency.
    pub fn find_raw_by_request_id(&self, request_id: &str) -> Result<Option<ExistingRawMatch>> {
        let db = self.connect()?;
        Ok(db
            .query_row(
                "SELECT raw_id, rel_path, content_sha256, body_sha256, created_at FROM raw_files WHERE request_id=?1",
                [request_id],
                |r| {
                    Ok(ExistingRawMatch {
                        raw_id: r.get(0)?,
                        rel_path: r.get(1)?,
                        content_sha256: r.get(2)?,
                        body_sha256: r.get(3)?,
                        created_at: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    /// Lookup existing imported raw file by exact `(body_sha256, normalized body)` for import dedup.
    pub fn find_imported_duplicate(
        &self,
        body_sha256: &str,
        body: &str,
    ) -> Result<Option<(String, String)>> {
        let db = self.connect()?;
        let target = body.trim_end_matches(['\r', '\n']);
        let mut stmt = db.prepare(
            "SELECT raw_id, rel_path, body FROM raw_files
             WHERE body_sha256=?1 AND origin='imported'
             ORDER BY created_at ASC, rel_path ASC",
        )?;
        for row in stmt.query_map([body_sha256], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (raw_id, rel_path, stored_body) = row?;
            if stored_body.trim_end_matches(['\r', '\n']) == target {
                return Ok(Some((raw_id, rel_path)));
            }
        }
        Ok(None)
    }

    /// Resolve a `page_id` to its current canonical `rel_path`.
    pub fn resolve_wiki_path_by_id(&self, page_id: &str) -> Result<Option<String>> {
        let db = self.connect()?;
        Ok(db
            .query_row(
                "SELECT rel_path FROM wiki_pages WHERE page_id=?1 ORDER BY duplicate_id_conflict ASC, rel_path ASC LIMIT 1",
                [page_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Resolve a `raw_id` to its current canonical `rel_path`.
    pub fn resolve_raw_path_by_id(&self, raw_id: &str) -> Result<Option<String>> {
        let db = self.connect()?;
        Ok(db
            .query_row(
                "SELECT rel_path FROM raw_files WHERE raw_id=?1",
                [raw_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Return all active `wiki/` rel_paths referencing `raw_rel_path`.
    pub fn wiki_paths_referencing_raw(&self, raw_rel_path: &str) -> Result<Vec<String>> {
        let db = self.connect()?;
        let mut stmt = db.prepare(
            "SELECT wiki_rel_path FROM wiki_sources WHERE raw_rel_path=?1 ORDER BY wiki_rel_path ASC",
        )?;
        let rows = stmt
            .query_map([raw_rel_path], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Check whether a raw path has `authorship == 'imported_unknown'`.
    pub fn raw_is_imported(&self, raw_rel_path: &str) -> Result<bool> {
        let db = self.connect()?;
        Ok(db
            .query_row(
                "SELECT authorship='imported_unknown' FROM raw_files WHERE rel_path=?1",
                [raw_rel_path],
                |r| r.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// List active `wiki/` pages with filtering & pagination.
    pub fn list_wiki(&self, query: &WikiListQuery) -> Result<WikiListPage> {
        if let Some(q) = query.query.as_deref()
            && !q.trim().is_empty()
        {
            let limit = if query.limit == 0 {
                40
            } else {
                query.limit.min(100)
            };
            let res = self.search_fts(
                &FtsSearchRequest {
                    queries: vec![q.trim().to_owned()],
                    scope: SearchScopeKind::Wiki,
                    collection_id: query.collection_id.clone(),
                    pinned: query.pinned,
                    limit,
                    offset: query.offset,
                    excerpt_chars: 240,
                    ..Default::default()
                },
                None,
                false,
            )?;
            let db = self.connect()?;
            let mut items = Vec::with_capacity(res.items.len());
            for hit in res.items {
                if let Some(summary) =
                    self.read_wiki_summary_in(&db, &hit.record_key.rel_path, Some(hit.snippet))?
                {
                    items.push(summary);
                }
            }
            return Ok(WikiListPage {
                total: query.offset + items.len() + usize::from(res.has_more),
                next_offset: res.next_offset,
                items,
            });
        }

        let db = self.connect()?;
        let mut filters = vec!["1=1".to_owned()];
        let mut args: Vec<Value> = Vec::new();
        if let Some(col) = &query.collection_id {
            args.push(Value::from(col.clone()));
            filters.push(format!(
                "EXISTS(SELECT 1 FROM wiki_collections wc WHERE wc.rel_path=w.rel_path AND wc.collection_id=?{})",
                args.len()
            ));
        }
        if query.pinned {
            filters.push("w.pinned=1".into());
        }
        let where_clause = filters.join(" AND ");
        let total: i64 = db.query_row(
            &format!("SELECT count(*) FROM wiki_pages w WHERE {where_clause}"),
            rusqlite::params_from_iter(args.clone()),
            |r| r.get(0),
        )?;
        let limit = if query.limit == 0 {
            40
        } else {
            query.limit.min(100)
        };
        let order = if query.oldest {
            "w.updated_at ASC, w.rel_path ASC"
        } else {
            "w.pinned DESC, w.updated_at DESC, w.rel_path ASC"
        };
        args.push(Value::from((limit + 1) as i64));
        let p_lim = args.len();
        args.push(Value::from(query.offset as i64));
        let p_off = args.len();
        let sql = format!(
            "SELECT w.rel_path, w.page_id, w.title, w.summary, w.body, w.collections_json, w.pinned, w.has_imported, w.content_sha256, w.updated_at, w.evicted_in_icloud, w.frontmatter_error, w.duplicate_id_conflict
             FROM wiki_pages w WHERE {where_clause} ORDER BY {order} LIMIT ?{p_lim} OFFSET ?{p_off}"
        );
        let mut stmt = db.prepare(&sql)?;
        let mut items: Vec<WikiPageSummary> = stmt
            .query_map(rusqlite::params_from_iter(args), |r| {
                let rel_path: String = r.get(0)?;
                let page_id: String = r.get(1)?;
                let title: String = r.get(2)?;
                let summary: String = r.get(3)?;
                let body: String = r.get(4)?;
                let cols_json: String = r.get(5)?;
                let collections: Vec<String> = serde_json::from_str(&cols_json).unwrap_or_default();
                let snippet = if !summary.is_empty() {
                    summary.clone()
                } else {
                    truncate_chars(&body, 180)
                };
                Ok(WikiPageSummary {
                    record_key: RecordKey {
                        kind: RecordKind::Wiki,
                        id: page_id,
                        rel_path,
                    },
                    title,
                    summary,
                    snippet,
                    collections,
                    pinned: r.get::<_, i64>(6)? != 0,
                    has_imported: r.get::<_, i64>(7)? != 0,
                    content_sha256: r.get(8)?,
                    updated_at: r.get(9)?,
                    evicted_in_icloud: r.get::<_, i64>(10)? != 0,
                    frontmatter_error: r.get::<_, i64>(11)? != 0,
                    duplicate_id_conflict: r.get::<_, i64>(12)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = items.len() > limit;
        if has_more {
            items.truncate(limit);
        }
        Ok(WikiListPage {
            next_offset: has_more.then_some(query.offset + items.len()),
            items,
            total: total as usize,
        })
    }

    fn read_wiki_summary_in(
        &self,
        db: &Connection,
        rel_path: &str,
        snippet_override: Option<String>,
    ) -> Result<Option<WikiPageSummary>> {
        Ok(db
            .query_row(
                "SELECT rel_path, page_id, title, summary, body, collections_json, pinned, has_imported, content_sha256, updated_at, evicted_in_icloud, frontmatter_error, duplicate_id_conflict
                 FROM wiki_pages WHERE rel_path=?1",
                [rel_path],
                |r| {
                    let rel_path: String = r.get(0)?;
                    let page_id: String = r.get(1)?;
                    let summary: String = r.get(3)?;
                    let body: String = r.get(4)?;
                    let cols_json: String = r.get(5)?;
                    let collections: Vec<String> =
                        serde_json::from_str(&cols_json).unwrap_or_default();
                    let snippet = snippet_override.unwrap_or_else(|| {
                        if !summary.is_empty() {
                            summary.clone()
                        } else {
                            truncate_chars(&body, 180)
                        }
                    });
                    Ok(WikiPageSummary {
                        record_key: RecordKey {
                            kind: RecordKind::Wiki,
                            id: page_id,
                            rel_path,
                        },
                        title: r.get(2)?,
                        summary,
                        snippet,
                        collections,
                        pinned: r.get::<_, i64>(6)? != 0,
                        has_imported: r.get::<_, i64>(7)? != 0,
                        content_sha256: r.get(8)?,
                        updated_at: r.get(9)?,
                        evicted_in_icloud: r.get::<_, i64>(10)? != 0,
                        frontmatter_error: r.get::<_, i64>(11)? != 0,
                        duplicate_id_conflict: r.get::<_, i64>(12)? != 0,
                    })
                },
            )
            .optional()?)
    }

    /// Read full cached `WikiPageDetail` with resolved provenance (`available: false` if a raw source was trashed/purged).
    pub fn read_wiki_detail(&self, rel_path: &str) -> Result<Option<WikiPageDetail>> {
        let db = self.connect()?;
        let row = db
            .query_row(
                "SELECT rel_path, page_id, title, summary, body, collections_json, pinned, has_imported, content_sha256, created_at, updated_at, evicted_in_icloud, frontmatter_error, duplicate_id_conflict
                 FROM wiki_pages WHERE rel_path=?1",
                [rel_path],
                |r| {
                    let cols_json: String = r.get(5)?;
                    Ok(WikiPageDetail {
                        record_key: RecordKey {
                            kind: RecordKind::Wiki,
                            id: r.get(1)?,
                            rel_path: r.get(0)?,
                        },
                        title: r.get(2)?,
                        summary: r.get(3)?,
                        body: r.get(4)?,
                        collections: serde_json::from_str(&cols_json).unwrap_or_default(),
                        pinned: r.get::<_, i64>(6)? != 0,
                        has_imported: r.get::<_, i64>(7)? != 0,
                        sources: Vec::new(),
                        content_sha256: r.get(8)?,
                        created_at: r.get(9)?,
                        updated_at: r.get(10)?,
                        evicted_in_icloud: r.get::<_, i64>(11)? != 0,
                        frontmatter_error: r.get::<_, i64>(12)? != 0,
                        duplicate_id_conflict: r.get::<_, i64>(13)? != 0,
                    })
                },
            )
            .optional()?;
        let Some(mut detail) = row else {
            return Ok(None);
        };
        let mut src_stmt = db.prepare(
            "SELECT ws.raw_rel_path, rf.raw_id, rf.origin, rf.source_app, rf.authorship, rf.created_at, rf.body
             FROM wiki_sources ws
             LEFT JOIN raw_files rf ON rf.rel_path = ws.raw_rel_path
             WHERE ws.wiki_rel_path = ?1
             ORDER BY ws.raw_rel_path ASC",
        )?;
        let sources = src_stmt
            .query_map([rel_path], |r| {
                let raw_path: String = r.get(0)?;
                let found_id: Option<String> = r.get(1)?;
                let available = found_id.is_some();
                let raw_id = found_id
                    .or_else(|| layout::raw_id_from_rel_path(&raw_path))
                    .unwrap_or_else(|| raw_path.clone());
                let origin = r
                    .get::<_, Option<String>>(2)?
                    .and_then(|s| RawOrigin::parse(&s));
                let source_app: Option<String> = r.get(3)?;
                let authorship = r
                    .get::<_, Option<String>>(4)?
                    .and_then(|s| Authorship::parse(&s));
                let created_at: Option<i64> = r.get(5)?;
                let excerpt = r
                    .get::<_, Option<String>>(6)?
                    .map(|b| truncate_chars(&b, 240));
                Ok(ResolvedSource {
                    raw_path,
                    raw_id,
                    available,
                    origin,
                    source_app,
                    authorship,
                    created_at,
                    excerpt,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        detail.sources = sources;
        Ok(Some(detail))
    }

    /// List `raw/` notes with derived 5-state compile machine (`pending | compiled | raw_only | undone | compile_failed`).
    pub fn list_raw(
        &self,
        query: &RawListQuery,
        compile_errors: &HashMap<String, String>,
    ) -> Result<RawListPage> {
        let db = self.connect()?;
        let mut stmt = db.prepare(
            "SELECT r.rel_path, r.raw_id, r.origin, r.source_app, r.authorship, r.project, r.file_name, r.title, r.body, r.created_at, r.evicted_in_icloud,
                    o.status, o.reason
             FROM raw_files r
             LEFT JOIN raw_overrides o ON o.raw_rel_path = r.rel_path
             ORDER BY r.created_at DESC, r.rel_path DESC",
        )?;

        let mut wiki_map: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut wstmt = db.prepare(
                "SELECT raw_rel_path, wiki_rel_path FROM wiki_sources ORDER BY wiki_rel_path ASC",
            )?;
            for row in
                wstmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            {
                let (raw_p, wiki_p) = row?;
                wiki_map.entry(raw_p).or_default().push(wiki_p);
            }
        }

        let needle = query
            .query
            .as_deref()
            .map(|q| normalize_nfc(q.trim()).to_lowercase())
            .filter(|q| !q.is_empty());

        let mut pending_count = 0usize;
        let mut filtered = Vec::new();
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, i64>(10)? != 0,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, Option<String>>(12)?,
            ))
        })?;

        for row in rows {
            let (
                rel_path,
                raw_id,
                origin_s,
                source_app,
                auth_s,
                project,
                file_name,
                title,
                body,
                created_at,
                evicted_in_icloud,
                override_status_s,
                override_reason,
            ) = row?;

            let compiled_wiki_paths = wiki_map.remove(&rel_path).unwrap_or_default();
            let error_code = compile_errors.get(&raw_id).cloned();
            let status = derive_raw_status(
                !compiled_wiki_paths.is_empty(),
                override_status_s.as_deref(),
                error_code.is_some(),
            );
            if status == RawCompileStatus::Pending {
                pending_count += 1;
            }
            if query.status.is_some_and(|want| want != status) {
                continue;
            }
            let origin = RawOrigin::parse(&origin_s).unwrap_or(RawOrigin::User);
            if query.origin.is_some_and(|want| want != origin) {
                continue;
            }
            if query
                .project
                .as_deref()
                .is_some_and(|p| project.as_deref() != Some(p))
            {
                continue;
            }
            if let Some(ref q) = needle {
                let hay = format!(
                    "{} {} {} {}",
                    title.as_deref().unwrap_or(""),
                    body,
                    project.as_deref().unwrap_or(""),
                    file_name.as_deref().unwrap_or("")
                )
                .to_lowercase();
                if !hay.contains(q) {
                    continue;
                }
            }
            filtered.push(RawNoteSummary {
                record_key: RecordKey {
                    kind: RecordKind::Raw,
                    id: raw_id.clone(),
                    rel_path,
                },
                raw_id,
                title,
                snippet: truncate_chars(&body, 200),
                origin,
                source_app,
                authorship: Authorship::parse(&auth_s).unwrap_or(Authorship::User),
                project,
                file_name,
                status,
                compiled_wiki_paths,
                error_code,
                override_reason,
                created_at,
                evicted_in_icloud,
            });
        }

        let total = filtered.len();
        let limit = if query.limit == 0 {
            40
        } else {
            query.limit.min(100)
        };
        let items: Vec<RawNoteSummary> = filtered
            .into_iter()
            .skip(query.offset)
            .take(limit)
            .collect();
        let has_more = query.offset + items.len() < total;
        Ok(RawListPage {
            next_offset: has_more.then_some(query.offset + items.len()),
            items,
            pending_count,
            total,
        })
    }

    /// Read full cached `RawNoteDetail` by `raw_id`.
    pub fn read_raw_detail(
        &self,
        raw_id: &str,
        compile_errors: &HashMap<String, String>,
    ) -> Result<Option<RawNoteDetail>> {
        let db = self.connect()?;
        let row = db
            .query_row(
                "SELECT r.rel_path, r.raw_id, r.request_id, r.origin, r.source_app, r.authorship, r.project, r.session_uri, r.file_name, r.title, r.context, r.body, r.content_sha256, r.created_at, r.evicted_in_icloud, o.status, o.reason
                 FROM raw_files r
                 LEFT JOIN raw_overrides o ON o.raw_rel_path = r.rel_path
                 WHERE r.raw_id=?1",
                [raw_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, String>(11)?,
                        r.get::<_, String>(12)?,
                        r.get::<_, i64>(13)?,
                        r.get::<_, i64>(14)? != 0,
                        r.get::<_, Option<String>>(15)?,
                        r.get::<_, Option<String>>(16)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            rel_path,
            raw_id,
            request_id,
            origin_s,
            source_app,
            auth_s,
            project,
            session_uri,
            file_name,
            title,
            context,
            body,
            content_sha256,
            created_at,
            evicted_in_icloud,
            override_status_s,
            override_reason,
        )) = row
        else {
            return Ok(None);
        };
        let compiled_wiki_paths = self.wiki_paths_referencing_raw(&rel_path)?;
        let error_code = compile_errors.get(&raw_id).cloned();
        let status = derive_raw_status(
            !compiled_wiki_paths.is_empty(),
            override_status_s.as_deref(),
            error_code.is_some(),
        );
        Ok(Some(RawNoteDetail {
            record_key: RecordKey {
                kind: RecordKind::Raw,
                id: raw_id.clone(),
                rel_path,
            },
            frontmatter: RawFrontmatter {
                id: raw_id,
                request_id,
                created_at: mtime_to_rfc3339(created_at.saturating_mul(1_000_000)),
                origin: RawOrigin::parse(&origin_s).unwrap_or(RawOrigin::User),
                source_app,
                authorship: Authorship::parse(&auth_s).unwrap_or(Authorship::User),
                project,
                session_uri,
                file_name,
                title,
                context,
                extra: Vec::new(),
            },
            body,
            content_sha256,
            status,
            compiled_wiki_paths,
            error_code,
            override_reason,
            created_at,
            evicted_in_icloud,
        }))
    }

    /// Trigram FTS5 search + `<3-char` `instr()` literal fallback with BM25 weighting and
    /// 500ms SQLite progress budget.
    pub fn search_fts(
        &self,
        request: &FtsSearchRequest,
        compile_errors: Option<&HashMap<String, String>>,
        sync_stale: bool,
    ) -> Result<FtsSearchResult> {
        if request.queries.is_empty() || request.queries.len() > 4 {
            return Err(VaultError::Invalid);
        }
        let limit = if request.limit == 0 {
            8
        } else {
            request.limit.min(100)
        };
        let excerpt_chars = if request.excerpt_chars == 0 {
            400
        } else {
            request.excerpt_chars.min(3000)
        };

        let db = self.connect()?;
        let started = Instant::now();
        db.progress_handler(
            1000,
            Some(move || started.elapsed() > Duration::from_millis(500)),
        )?;

        let mut scored: HashMap<String, (FtsSearchHit, f64)> = HashMap::new();
        let search_wiki = matches!(request.scope, SearchScopeKind::Wiki | SearchScopeKind::All);
        let search_raw = matches!(request.scope, SearchScopeKind::Raw | SearchScopeKind::All)
            && request.collection_id.is_none()
            && !request.pinned;

        for (q_idx, raw_q) in request.queries.iter().enumerate() {
            let terms: Vec<String> = normalize_nfc(raw_q.trim())
                .split_whitespace()
                .map(|t| t.to_lowercase())
                .filter(|t| !t.is_empty())
                .collect();
            if terms.is_empty() {
                continue;
            }

            if search_wiki {
                let hits = search_wiki_fts_query(
                    &db,
                    &terms,
                    request,
                    excerpt_chars,
                    limit + request.offset + 16,
                )?;
                for (rank, mut hit) in hits.into_iter().enumerate() {
                    let rrf = 1.0 / (60.0 + (rank as f64) + 1.0);
                    let key = format!("wiki:{}", hit.record_key.rel_path);
                    scored
                        .entry(key)
                        .and_modify(|(existing, total_score)| {
                            *total_score += rrf;
                            if !existing.matched_queries.contains(&q_idx) {
                                existing.matched_queries.push(q_idx);
                            }
                            existing.score = *total_score;
                        })
                        .or_insert_with(|| {
                            hit.matched_queries = vec![q_idx];
                            hit.score = rrf;
                            (hit, rrf)
                        });
                }
            }

            if search_raw {
                let hits = search_raw_fts_query(
                    &db,
                    &terms,
                    request,
                    compile_errors,
                    excerpt_chars,
                    limit + request.offset + 16,
                )?;
                for (rank, mut hit) in hits.into_iter().enumerate() {
                    // Slight preference for compiled wiki over raw when both match equally.
                    let rrf = 0.85 / (60.0 + (rank as f64) + 1.0);
                    let key = format!("raw:{}", hit.record_key.rel_path);
                    scored
                        .entry(key)
                        .and_modify(|(existing, total_score)| {
                            *total_score += rrf;
                            if !existing.matched_queries.contains(&q_idx) {
                                existing.matched_queries.push(q_idx);
                            }
                            existing.score = *total_score;
                        })
                        .or_insert_with(|| {
                            hit.matched_queries = vec![q_idx];
                            hit.score = rrf;
                            (hit, rrf)
                        });
                }
            }
        }

        db.progress_handler(0, None::<fn() -> bool>)?;

        let mut ranked: Vec<FtsSearchHit> = scored.into_values().map(|(h, _)| h).collect();
        ranked.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then(b.updated_at.cmp(&a.updated_at))
                .then(a.record_key.rel_path.cmp(&b.record_key.rel_path))
        });

        let has_more = ranked.len() > request.offset + limit;
        let items: Vec<FtsSearchHit> = ranked
            .into_iter()
            .skip(request.offset)
            .take(limit)
            .collect();
        Ok(FtsSearchResult {
            next_offset: (has_more && !items.is_empty()).then_some(request.offset + items.len()),
            items,
            has_more,
            sync_stale,
        })
    }

    /// List managed + folder + frontmatter collections with live active wiki page counts.
    pub fn list_collections(&self, managed: &[CollectionMeta]) -> Result<Vec<CollectionInfo>> {
        let db = self.connect()?;
        let mut counts: HashMap<String, (usize, String)> = HashMap::new();
        let mut stmt = db.prepare(
            "SELECT collection_id, count(*), min(source) FROM wiki_collections GROUP BY collection_id",
        )?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as usize,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (id, count, source) = row?;
            counts.insert(id, (count, source));
        }

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for c in managed {
            let count = counts.get(&c.id).map_or(0, |(n, _)| *n);
            seen.insert(c.id.clone());
            out.push(CollectionInfo {
                id: c.id.clone(),
                name: c.name.clone(),
                description: c.description.clone(),
                count,
                source: "managed".into(),
            });
        }
        let mut implicit: Vec<(String, usize, String)> = counts
            .into_iter()
            .filter(|(id, _)| !seen.contains(id))
            .map(|(id, (n, src))| (id, n, src))
            .collect();
        implicit.sort_by(|a, b| a.0.cmp(&b.0));
        for (id, count, src) in implicit {
            out.push(CollectionInfo {
                name: id.clone(),
                id,
                description: String::new(),
                count,
                source: src,
            });
        }
        Ok(out)
    }

    /// Count raw captures grouped by local calendar day (`YYYY-MM-DD`).
    pub fn activity_by_day(
        &self,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> Result<Vec<DayActivity>> {
        let db = self.connect()?;
        let mut stmt = db.prepare(
            "SELECT created_at FROM raw_files
             WHERE (?1 IS NULL OR created_at >= ?1) AND (?2 IS NULL OR created_at < ?2)
             ORDER BY created_at ASC",
        )?;
        let mut by_day: BTreeMap<String, usize> = BTreeMap::new();
        for row in stmt.query_map(params![since_ms, until_ms], |r| r.get::<_, i64>(0))? {
            let ms = row?;
            let day = Local
                .timestamp_millis_opt(ms)
                .single()
                .map(|dt| dt.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "1970-01-01".into());
            *by_day.entry(day).or_insert(0) += 1;
        }
        Ok(by_day
            .into_iter()
            .map(|(day, raw_count)| DayActivity { day, raw_count })
            .collect())
    }

    /// Quick counts for `VaultInfo`.
    pub fn counts(
        &self,
        compile_errors: &HashMap<String, String>,
    ) -> Result<(usize, usize, usize)> {
        let db = self.connect()?;
        let wiki_count: i64 = db.query_row("SELECT count(*) FROM wiki_pages", [], |r| r.get(0))?;
        let raw_count: i64 = db.query_row("SELECT count(*) FROM raw_files", [], |r| r.get(0))?;
        let mut stmt = db.prepare(
            "SELECT r.raw_id FROM raw_files r
             WHERE NOT EXISTS(SELECT 1 FROM wiki_sources ws WHERE ws.raw_rel_path = r.rel_path)
               AND NOT EXISTS(SELECT 1 FROM raw_overrides o WHERE o.raw_rel_path = r.rel_path)",
        )?;
        let mut pending = 0usize;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let raw_id = row?;
            if !compile_errors.contains_key(&raw_id) {
                pending += 1;
            }
        }
        Ok((wiki_count as usize, raw_count as usize, pending))
    }

    /// Incremental UI invalidation cursor (compatible with `resources.ts`).
    pub fn library_changes(&self, cursor: Option<&ChangeCursor>) -> Result<LibraryChanges> {
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let epoch: String =
            tx.query_row("SELECT value FROM cache_meta WHERE key='epoch'", [], |r| {
                r.get(0)
            })?;
        let (first, last): (i64, i64) = tx.query_row(
            "SELECT COALESCE(MIN(seq),0), COALESCE(MAX(seq),0) FROM ui_changes",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut reset =
            cursor.is_none_or(|c| c.epoch != epoch || c.sequence < first - 1 || c.sequence > last);
        let changes = if reset {
            Vec::new()
        } else {
            tx.prepare(
                "SELECT domain, entity, MAX(external) FROM ui_changes WHERE seq > ?1
                 GROUP BY domain, entity ORDER BY domain, entity LIMIT 513",
            )?
            .query_map([cursor.map_or(0, |c| c.sequence)], |r| {
                Ok(ResourceChange {
                    domain: r.get(0)?,
                    entity: r.get(1)?,
                    external: r.get::<_, i64>(2)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        reset |= changes.len() > 512;
        Ok(LibraryChanges {
            cursor: ChangeCursor {
                epoch,
                sequence: last,
            },
            reset,
            changes: if reset { Vec::new() } else { changes },
        })
    }
}

pub(crate) fn derive_raw_status(
    has_active_wiki_ref: bool,
    override_status: Option<&str>,
    has_compile_error: bool,
) -> RawCompileStatus {
    if has_active_wiki_ref {
        RawCompileStatus::Compiled
    } else if let Some(ov) = override_status.and_then(RawOverrideStatus::parse) {
        match ov {
            RawOverrideStatus::RawOnly => RawCompileStatus::RawOnly,
            RawOverrideStatus::Undone => RawCompileStatus::Undone,
        }
    } else if has_compile_error {
        RawCompileStatus::CompileFailed
    } else {
        RawCompileStatus::Pending
    }
}

fn open_cache_connection(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(750))?;
    db.pragma_update(None, "foreign_keys", true)?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    db.pragma_update(None, "secure_delete", true)?;
    Ok(db)
}

fn insert_ui_change(db: &Connection, domain: &str, entity: &str, external: bool) -> Result<()> {
    db.execute(
        "INSERT INTO ui_changes(domain, entity, external) VALUES(?1, ?2, ?3)",
        params![domain, entity, i64::from(external)],
    )?;
    let last_seq = db.last_insert_rowid();
    if last_seq > UI_CHANGES_BOUND {
        db.execute(
            "DELETE FROM ui_changes WHERE seq <= ?1",
            [last_seq - UI_CHANGES_BOUND],
        )?;
    }
    Ok(())
}

fn upsert_raw_tx(db: &Connection, item: &RawUpsert) -> Result<()> {
    let fm = &item.parsed.frontmatter;
    let norm_key = norm_path_key(&item.rel_path);
    db.execute(
        "INSERT INTO raw_files(rel_path, norm_path_key, raw_id, request_id, origin, source_app, authorship, project, session_uri, file_name, title, context, body, content_sha256, body_sha256, evicted_in_icloud, mtime_ns, size_bytes, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 0, ?16, ?17, ?18)
         ON CONFLICT(rel_path) DO UPDATE SET
           norm_path_key=excluded.norm_path_key, raw_id=excluded.raw_id, request_id=excluded.request_id,
           origin=excluded.origin, source_app=excluded.source_app, authorship=excluded.authorship,
           project=excluded.project, session_uri=excluded.session_uri, file_name=excluded.file_name,
           title=excluded.title, context=excluded.context, body=excluded.body,
           content_sha256=excluded.content_sha256, body_sha256=excluded.body_sha256,
           evicted_in_icloud=0, mtime_ns=excluded.mtime_ns, size_bytes=excluded.size_bytes,
           created_at=excluded.created_at",
        params![
            item.rel_path,
            norm_key,
            fm.id,
            fm.request_id,
            fm.origin.as_str(),
            fm.source_app,
            fm.authorship.as_str(),
            fm.project,
            fm.session_uri,
            fm.file_name,
            fm.title,
            fm.context,
            item.parsed.body,
            item.content_sha256,
            item.body_sha256,
            item.mtime_ns,
            item.size_bytes,
            item.created_at
        ],
    )?;
    db.execute("DELETE FROM raw_fts WHERE rel_path=?1", [&item.rel_path])?;
    let body_indexed = layout::truncate_utf8_bytes(&item.parsed.body, MAX_FTS_INDEX_BYTES);
    let origin_meta = format!(
        "{} {} {} {}",
        fm.origin.as_str(),
        fm.source_app,
        fm.project.as_deref().unwrap_or(""),
        fm.file_name.as_deref().unwrap_or("")
    );
    db.execute(
        "INSERT INTO raw_fts(rel_path, title, context, body, origin_meta) VALUES(?1, ?2, ?3, ?4, ?5)",
        params![
            item.rel_path,
            fm.title.as_deref().unwrap_or(""),
            fm.context.as_deref().unwrap_or(""),
            body_indexed,
            origin_meta
        ],
    )?;
    Ok(())
}

fn upsert_wiki_tx(db: &Connection, item: &WikiUpsert) -> Result<()> {
    let fm = &item.parsed.frontmatter;
    let norm_key = norm_path_key(&item.rel_path);
    let mut all_cols = fm.collections.clone();
    if let Some(fc) = &item.folder_col
        && !all_cols.contains(fc)
    {
        all_cols.push(fc.clone());
    }
    all_cols.sort();
    all_cols.dedup();
    let cols_json = serde_json::to_string(&all_cols).unwrap_or_else(|_| "[]".into());

    db.execute(
        "INSERT INTO wiki_pages(rel_path, norm_path_key, page_id, title, summary, body, collections_json, pinned, has_imported, frontmatter_error, duplicate_id_conflict, evicted_in_icloud, content_sha256, mtime_ns, size_bytes, created_at, updated_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, 0, ?11, ?12, ?13, ?14, ?15)
         ON CONFLICT(rel_path) DO UPDATE SET
           norm_path_key=excluded.norm_path_key, page_id=excluded.page_id, title=excluded.title,
           summary=excluded.summary, body=excluded.body, collections_json=excluded.collections_json,
           pinned=excluded.pinned, has_imported=excluded.has_imported,
           frontmatter_error=excluded.frontmatter_error, evicted_in_icloud=0,
           content_sha256=excluded.content_sha256, mtime_ns=excluded.mtime_ns,
           size_bytes=excluded.size_bytes, created_at=excluded.created_at, updated_at=excluded.updated_at",
        params![
            item.rel_path,
            norm_key,
            fm.id,
            fm.title,
            fm.summary,
            item.parsed.body,
            cols_json,
            i64::from(fm.pinned),
            i64::from(fm.has_imported),
            i64::from(item.parsed.frontmatter_error),
            item.content_sha256,
            item.mtime_ns,
            item.size_bytes,
            item.created_at,
            item.updated_at
        ],
    )?;

    db.execute(
        "DELETE FROM wiki_collections WHERE rel_path=?1",
        [&item.rel_path],
    )?;
    for col in &fm.collections {
        db.execute(
            "INSERT OR IGNORE INTO wiki_collections(rel_path, collection_id, source) VALUES(?1, ?2, 'frontmatter')",
            params![item.rel_path, col],
        )?;
    }
    if let Some(fc) = &item.folder_col {
        db.execute(
            "INSERT OR IGNORE INTO wiki_collections(rel_path, collection_id, source) VALUES(?1, ?2, 'folder')",
            params![item.rel_path, fc],
        )?;
    }

    db.execute(
        "DELETE FROM wiki_sources WHERE wiki_rel_path=?1",
        [&item.rel_path],
    )?;
    for src in &item.parsed.all_raw_sources {
        db.execute(
            "INSERT OR IGNORE INTO wiki_sources(wiki_rel_path, raw_rel_path) VALUES(?1, ?2)",
            params![item.rel_path, src],
        )?;
    }

    db.execute(
        "DELETE FROM wiki_links WHERE from_rel_path=?1",
        [&item.rel_path],
    )?;
    for link in &item.parsed.wiki_links {
        db.execute(
            "INSERT OR IGNORE INTO wiki_links(from_rel_path, to_rel_path) VALUES(?1, ?2)",
            params![item.rel_path, link],
        )?;
    }

    db.execute("DELETE FROM wiki_fts WHERE rel_path=?1", [&item.rel_path])?;
    let body_indexed = layout::truncate_utf8_bytes(&item.parsed.body, MAX_FTS_INDEX_BYTES);
    db.execute(
        "INSERT INTO wiki_fts(rel_path, title, summary, body, collections) VALUES(?1, ?2, ?3, ?4, ?5)",
        params![
            item.rel_path,
            fm.title,
            fm.summary,
            body_indexed,
            all_cols.join(" ")
        ],
    )?;
    Ok(())
}

/// Recompute authoritative `has_imported` (from joined `raw_files.authorship`) and
/// `duplicate_id_conflict` (when Finder `Cmd+D` or iCloud conflict copies share a `page_id`).
fn recompute_derived_wiki_flags(db: &Connection) -> Result<()> {
    db.execute(
        "UPDATE wiki_pages SET has_imported = EXISTS(
            SELECT 1 FROM wiki_sources ws
            JOIN raw_files rf ON rf.rel_path = ws.raw_rel_path
            WHERE ws.wiki_rel_path = wiki_pages.rel_path
              AND rf.authorship = 'imported_unknown'
         )",
        [],
    )?;

    // Mark secondary copies sharing a `page_id` (earliest lexicographic `rel_path` stays primary).
    db.execute("UPDATE wiki_pages SET duplicate_id_conflict = 0", [])?;
    db.execute(
        "UPDATE wiki_pages SET duplicate_id_conflict = 1
         WHERE EXISTS(
            SELECT 1 FROM wiki_pages other
            WHERE other.page_id = wiki_pages.page_id
              AND other.rel_path < wiki_pages.rel_path
         )",
        [],
    )?;
    Ok(())
}

fn search_wiki_fts_query(
    db: &Connection,
    terms: &[String],
    request: &FtsSearchRequest,
    excerpt_chars: usize,
    budget: usize,
) -> Result<Vec<FtsSearchHit>> {
    let mut values: Vec<Value> = Vec::new();
    let mut predicates: Vec<String> = Vec::new();
    let mut indexed_terms = Vec::new();

    for term in terms {
        if term.chars().count() >= 3 {
            indexed_terms.push(format!("\"{}\"", term.replace('"', "\"\"")));
        } else {
            values.push(Value::from(term.clone()));
            let p = values.len();
            predicates.push(format!(
                "instr(lower(f.title || ' ' || f.summary || ' ' || f.body || ' ' || f.collections), ?{p}) > 0"
            ));
        }
    }

    let order_weight = if indexed_terms.is_empty() {
        "0.0"
    } else {
        values.push(Value::from(indexed_terms.join(" AND ")));
        let p = values.len();
        predicates.push(format!("wiki_fts MATCH ?{p}"));
        "bm25(wiki_fts, 0.0, 8.0, 3.0, 1.0, 2.0)"
    };

    if let Some(col) = &request.collection_id {
        values.push(Value::from(col.clone()));
        let p = values.len();
        predicates.push(format!(
            "EXISTS(SELECT 1 FROM wiki_collections wc WHERE wc.rel_path=w.rel_path AND wc.collection_id=?{p})"
        ));
    }
    if request.pinned {
        predicates.push("w.pinned = 1".into());
    }
    if let Some(since) = request.since {
        values.push(Value::from(since));
        let p = values.len();
        predicates.push(format!("w.updated_at >= ?{p}"));
    }
    if let Some(until) = request.until {
        values.push(Value::from(until));
        let p = values.len();
        predicates.push(format!("w.updated_at < ?{p}"));
    }
    if let Some(origin) = request.origin {
        values.push(Value::from(origin.as_str().to_owned()));
        let p = values.len();
        predicates.push(format!(
            "EXISTS(SELECT 1 FROM wiki_sources ws JOIN raw_files rf ON rf.rel_path=ws.raw_rel_path WHERE ws.wiki_rel_path=w.rel_path AND rf.origin=?{p})"
        ));
    }
    if let Some(project) = &request.project {
        values.push(Value::from(project.clone()));
        let p = values.len();
        predicates.push(format!(
            "EXISTS(SELECT 1 FROM wiki_sources ws JOIN raw_files rf ON rf.rel_path=ws.raw_rel_path WHERE ws.wiki_rel_path=w.rel_path AND rf.project=?{p})"
        ));
    }

    let where_clause = if predicates.is_empty() {
        "1=1".to_owned()
    } else {
        predicates.join(" AND ")
    };
    let sql = format!(
        "SELECT w.rel_path, w.page_id, w.title, w.summary, w.body, w.collections_json, w.has_imported, w.updated_at, {order_weight} AS weight
         FROM wiki_fts f
         JOIN wiki_pages w ON w.rel_path = f.rel_path
         WHERE {where_clause}
         ORDER BY weight ASC, w.updated_at DESC, w.rel_path ASC
         LIMIT {budget}"
    );
    let mut stmt = db.prepare(&sql)?;
    let hits = stmt
        .query_map(rusqlite::params_from_iter(values), |r| {
            let rel_path: String = r.get(0)?;
            let page_id: String = r.get(1)?;
            let title: String = r.get(2)?;
            let summary: String = r.get(3)?;
            let body: String = r.get(4)?;
            let cols_json: String = r.get(5)?;
            let collections: Vec<String> = serde_json::from_str(&cols_json).unwrap_or_default();
            let snippet = build_excerpt(&body, &summary, terms, excerpt_chars);
            Ok(FtsSearchHit {
                citation: format!("memivy://wiki/{page_id}"),
                record_key: RecordKey {
                    kind: RecordKind::Wiki,
                    id: page_id,
                    rel_path,
                },
                title,
                snippet,
                collections,
                has_imported: r.get::<_, i64>(6)? != 0,
                compile_status: None,
                updated_at: r.get(7)?,
                score: 0.0,
                matched_queries: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hits)
}

fn search_raw_fts_query(
    db: &Connection,
    terms: &[String],
    request: &FtsSearchRequest,
    compile_errors: Option<&HashMap<String, String>>,
    excerpt_chars: usize,
    budget: usize,
) -> Result<Vec<FtsSearchHit>> {
    let mut values: Vec<Value> = Vec::new();
    let mut predicates: Vec<String> = Vec::new();
    let mut indexed_terms = Vec::new();

    for term in terms {
        if term.chars().count() >= 3 {
            indexed_terms.push(format!("\"{}\"", term.replace('"', "\"\"")));
        } else {
            values.push(Value::from(term.clone()));
            let p = values.len();
            predicates.push(format!(
                "instr(lower(f.title || ' ' || f.context || ' ' || f.body || ' ' || f.origin_meta), ?{p}) > 0"
            ));
        }
    }

    let order_weight = if indexed_terms.is_empty() {
        "0.0"
    } else {
        values.push(Value::from(indexed_terms.join(" AND ")));
        let p = values.len();
        predicates.push(format!("raw_fts MATCH ?{p}"));
        "bm25(raw_fts, 0.0, 5.0, 2.0, 1.0, 0.5)"
    };

    if let Some(origin) = request.origin {
        values.push(Value::from(origin.as_str().to_owned()));
        let p = values.len();
        predicates.push(format!("r.origin = ?{p}"));
    }
    if let Some(project) = &request.project {
        values.push(Value::from(project.clone()));
        let p = values.len();
        predicates.push(format!("r.project = ?{p}"));
    }
    if let Some(since) = request.since {
        values.push(Value::from(since));
        let p = values.len();
        predicates.push(format!("r.created_at >= ?{p}"));
    }
    if let Some(until) = request.until {
        values.push(Value::from(until));
        let p = values.len();
        predicates.push(format!("r.created_at < ?{p}"));
    }

    let where_clause = if predicates.is_empty() {
        "1=1".to_owned()
    } else {
        predicates.join(" AND ")
    };
    let sql = format!(
        "SELECT r.rel_path, r.raw_id, r.title, r.context, r.body, r.authorship, r.created_at,
                EXISTS(SELECT 1 FROM wiki_sources ws WHERE ws.raw_rel_path=r.rel_path) AS is_compiled,
                (SELECT o.status FROM raw_overrides o WHERE o.raw_rel_path=r.rel_path) AS ov_status,
                {order_weight} AS weight
         FROM raw_fts f
         JOIN raw_files r ON r.rel_path = f.rel_path
         WHERE {where_clause}
         ORDER BY weight ASC, r.created_at DESC, r.rel_path ASC
         LIMIT {budget}"
    );
    let mut stmt = db.prepare(&sql)?;
    let hits = stmt
        .query_map(rusqlite::params_from_iter(values), |r| {
            let rel_path: String = r.get(0)?;
            let raw_id: String = r.get(1)?;
            let title_opt: Option<String> = r.get(2)?;
            let context_opt: Option<String> = r.get(3)?;
            let body: String = r.get(4)?;
            let auth: String = r.get(5)?;
            let created_at: i64 = r.get(6)?;
            let is_compiled: bool = r.get::<_, i64>(7)? != 0;
            let ov_status: Option<String> = r.get(8)?;
            let has_err = compile_errors.is_some_and(|m| m.contains_key(&raw_id));
            let status = derive_raw_status(is_compiled, ov_status.as_deref(), has_err);
            let title = title_opt.unwrap_or_else(|| raw_id.clone());
            let snippet = build_excerpt(
                &body,
                context_opt.as_deref().unwrap_or(""),
                terms,
                excerpt_chars,
            );
            Ok(FtsSearchHit {
                citation: format!("memivy://raw/{raw_id}"),
                record_key: RecordKey {
                    kind: RecordKind::Raw,
                    id: raw_id,
                    rel_path,
                },
                title,
                snippet,
                collections: Vec::new(),
                has_imported: auth == "imported_unknown",
                compile_status: Some(status),
                updated_at: created_at,
                score: 0.0,
                matched_queries: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(hits)
}

fn build_excerpt(body: &str, fallback: &str, terms: &[String], max_chars: usize) -> String {
    let source = if body.trim().is_empty() {
        fallback
    } else {
        body
    };
    let lower = source.to_lowercase();
    let match_byte = terms
        .iter()
        .filter_map(|t| lower.find(t.as_str()))
        .min()
        .unwrap_or(0);
    // Find a safe char boundary slightly before match_byte (clamped to `source.len()` because
    // Unicode lowercasing can expand UTF-8 byte lengths, e.g. 'İ' -> "i\u{0307}").
    let mut start = match_byte.saturating_sub(80).min(source.len());
    while start > 0 && !source.is_char_boundary(start) {
        start -= 1;
    }
    let slice = &source[start..];
    truncate_chars(slice, max_chars)
}

/// Insert a cold dataless placeholder for an evicted iCloud `wiki/` file without reading its bytes.
fn insert_dataless_wiki_placeholder_tx(
    db: &Connection,
    rel_path: &str,
    mtime_ns: i64,
    size_bytes: i64,
) -> Result<()> {
    let norm_key = norm_path_key(rel_path);
    let page_id = format!("ext:{}", &sha256_hex(norm_key.as_bytes())[..12]);
    let title = frontmatter::fallback_title_from_body_or_path(rel_path, "");
    let folder_col = folder_collection_from_wiki_path(rel_path);
    let cols: Vec<String> = folder_col.iter().cloned().collect();
    let cols_json = serde_json::to_string(&cols).unwrap_or_else(|_| "[]".into());
    let ts_ms = mtime_ns / 1_000_000;
    db.execute(
        "INSERT OR IGNORE INTO wiki_pages(rel_path, norm_path_key, page_id, title, summary, body, collections_json, pinned, has_imported, frontmatter_error, duplicate_id_conflict, evicted_in_icloud, content_sha256, mtime_ns, size_bytes, created_at, updated_at)
         VALUES(?1, ?2, ?3, ?4, '', '', ?5, 0, 0, 0, 0, 1, '', ?6, ?7, ?8, ?8)",
        params![rel_path, norm_key, page_id, title, cols_json, mtime_ns, size_bytes, ts_ms],
    )?;
    if let Some(fc) = folder_col {
        db.execute(
            "INSERT OR IGNORE INTO wiki_collections(rel_path, collection_id, source) VALUES(?1, ?2, 'folder')",
            params![rel_path, fc],
        )?;
    }
    Ok(())
}

/// Insert a cold dataless placeholder for an evicted iCloud `raw/` file without reading its bytes.
fn insert_dataless_raw_placeholder_tx(
    db: &Connection,
    rel_path: &str,
    mtime_ns: i64,
    size_bytes: i64,
) -> Result<()> {
    let norm_key = norm_path_key(rel_path);
    let raw_id = layout::raw_id_from_rel_path(rel_path)
        .unwrap_or_else(|| format!("raw-{}", &sha256_hex(norm_key.as_bytes())[..12]));
    let ts_ms = mtime_ns / 1_000_000;
    db.execute(
        "INSERT OR IGNORE INTO raw_files(rel_path, norm_path_key, raw_id, request_id, origin, source_app, authorship, project, session_uri, file_name, title, context, body, content_sha256, body_sha256, evicted_in_icloud, mtime_ns, size_bytes, created_at)
         VALUES(?1, ?2, ?3, NULL, 'user', 'iCloud', 'user', NULL, NULL, NULL, NULL, NULL, '', '', '', 1, ?4, ?5, ?6)",
        params![rel_path, norm_key, raw_id, mtime_ns, size_bytes, ts_ms],
    )?;
    Ok(())
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.trim().chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn folder_collection_from_wiki_path(rel_path: &str) -> Option<String> {
    let rest = rel_path.strip_prefix("wiki/")?;
    let (dir, _) = rest.split_once('/')?;
    if dir.is_empty() || dir.starts_with('.') || dir == "_index" {
        return None;
    }
    Some(normalize_nfc(dir))
}

struct WalkedFile {
    rel_path: String,
    abs_path: PathBuf,
    meta: fs::Metadata,
    icloud_stub: bool,
}

fn walk_vault_files(
    vault_root: &Path,
    subdir: &str,
    skip_sub_index: bool,
) -> Result<Vec<WalkedFile>> {
    let root = vault_root.join(subdir);
    if !root.is_dir() || root.is_symlink() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut stack = vec![(root, subdir.to_owned())];
    while let Some((dir, rel_prefix)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name_raw) = name_os.to_str() else {
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            // Detect legacy `.<name>.icloud` stub files without reading them!
            if crate::fs_util::is_icloud_stub_name(name_raw) && meta.is_file() {
                let logical_raw = &name_raw[1..name_raw.len() - ".icloud".len()];
                let logical_nfc = normalize_nfc(logical_raw);
                let lower = logical_nfc.to_ascii_lowercase();
                if lower.ends_with(".md") || (subdir == "raw" && lower.ends_with(".txt")) {
                    let rel = format!("{rel_prefix}/{logical_nfc}");
                    out.push(WalkedFile {
                        rel_path: rel,
                        abs_path: dir.join(&logical_nfc),
                        meta,
                        icloud_stub: true,
                    });
                }
                continue;
            }
            if name_raw.starts_with('.') || is_ignored_fs_entry(name_raw) {
                continue;
            }
            let name_nfc = normalize_nfc(name_raw);
            let rel = format!("{rel_prefix}/{name_nfc}");
            if meta.is_dir() {
                if skip_sub_index && rel == SUB_INDEX_DIR_REL {
                    continue;
                }
                stack.push((path, rel));
            } else if meta.is_file() {
                let lower = name_nfc.to_ascii_lowercase();
                if lower.ends_with(".md") || (subdir == "raw" && lower.ends_with(".txt")) {
                    out.push(WalkedFile {
                        rel_path: rel,
                        abs_path: path,
                        meta,
                        icloud_stub: false,
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(out)
}

fn mtime_to_rfc3339(mtime_ns: i64) -> String {
    let secs = mtime_ns.div_euclid(1_000_000_000);
    let nsecs = mtime_ns.rem_euclid(1_000_000_000) as u32;
    Utc.timestamp_opt(secs, nsecs)
        .single()
        .map(|dt| dt.with_timezone(&Local).to_rfc3339())
        .unwrap_or_else(|| Local::now().to_rfc3339())
}

pub(crate) fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// Idempotency lookup result for `raw_files.request_id`.
#[derive(Clone, Debug)]
pub struct ExistingRawMatch {
    pub raw_id: String,
    pub rel_path: String,
    pub content_sha256: String,
    pub body_sha256: String,
    pub created_at: i64,
}

struct CachedWikiRow {
    rel_path: String,
    #[allow(dead_code)]
    page_id: String,
    title: String,
    summary: String,
    collections_json: String,
    pinned: bool,
    content_sha256: String,
    mtime_ns: i64,
    size_bytes: i64,
    evicted_in_icloud: bool,
}

struct CachedRawRow {
    #[allow(dead_code)]
    rel_path: String,
    content_sha256: String,
    mtime_ns: i64,
    size_bytes: i64,
    evicted_in_icloud: bool,
}

struct RawUpsert {
    rel_path: String,
    parsed: frontmatter::ParsedRawDoc,
    content_sha256: String,
    body_sha256: String,
    mtime_ns: i64,
    size_bytes: i64,
    created_at: i64,
}

struct WikiUpsert {
    rel_path: String,
    parsed: frontmatter::ParsedWikiDoc,
    folder_col: Option<String>,
    content_sha256: String,
    mtime_ns: i64,
    size_bytes: i64,
    created_at: i64,
    updated_at: i64,
}
