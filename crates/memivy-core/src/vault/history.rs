//! Content-addressed gzipped blob store (`history/objects/<2>/<62>.gz`), 2-phase atomic
//! multi-file commits via `state.db.pending_ops`, crash recovery, 1-click conflict-checked
//! undo (with automatic `.memivy/raw-overrides.json` `undone` marking), and lazy GC.
use super::{
    frontmatter,
    layout::{self, RAW_OVERRIDES_REL, safe_vault_join},
    state_db::{StateDb, now_ms},
    types::*,
};
use crate::fs_util::{
    ensure_private_dir, is_dataless, is_path_evicted_in_icloud, sha256_hex, write_atomic,
};
use chrono::Local;
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use rusqlite::{TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const DEFAULT_GC_MAX_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB
pub const DEFAULT_GC_RETENTION_DAYS: u64 = 30;
pub const DEFAULT_GC_MIN_VERSIONS_PER_PAGE: usize = 20;
pub const DEFAULT_GC_MIN_RECENT_OPS: usize = 100;

/// Content-addressed gzipped blob store under `<app_dir>/vaults/<vault_id>/history/objects/`.
#[derive(Clone, Debug)]
pub struct BlobStore {
    objects_dir: PathBuf,
}

impl BlobStore {
    pub fn open(vault_local_dir: &Path) -> Result<Self> {
        let objects_dir = vault_local_dir.join("history/objects");
        ensure_private_dir(&objects_dir)?;
        Ok(Self { objects_dir })
    }

    pub fn object_path(&self, sha256: &str) -> Result<PathBuf> {
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(VaultError::Invalid);
        }
        let lower = sha256.to_ascii_lowercase();
        Ok(self
            .objects_dir
            .join(&lower[0..2])
            .join(format!("{}.gz", &lower[2..])))
    }

    pub fn exists(&self, sha256: &str) -> bool {
        self.object_path(sha256).ok().is_some_and(|p| p.is_file())
    }

    /// Store raw UTF-8 bytes gzipped by SHA-256 (idempotent, atomic, fsynced).
    pub fn put(&self, raw_bytes: &[u8]) -> Result<String> {
        let hash = sha256_hex(raw_bytes);
        let path = self.object_path(&hash)?;
        if path.is_file() {
            return Ok(hash);
        }
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(raw_bytes)?;
        let gz_bytes = encoder.finish()?;
        write_atomic(&path, &gz_bytes, Some(0o600))?;
        Ok(hash)
    }

    /// Read and SHA-256 verify raw bytes for `sha256`. Returns `Ok(None)` if pruned/missing.
    pub fn get(&self, sha256: &str) -> Result<Option<Vec<u8>>> {
        let path = self.object_path(sha256)?;
        if !path.is_file() {
            return Ok(None);
        }
        let gz_bytes = fs::read(&path)?;
        let mut decoder = GzDecoder::new(&gz_bytes[..]);
        let mut raw = Vec::new();
        decoder.read_to_end(&mut raw)?;
        if sha256_hex(&raw) != sha256.to_ascii_lowercase() {
            return Err(VaultError::Integrity);
        }
        Ok(Some(raw))
    }

    /// Remove a blob file directly (used by GC and permanent Trash erasure).
    pub fn delete(&self, sha256: &str) -> Result<bool> {
        let path = self.object_path(sha256)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Enumerate all `(sha256_hex, file_size_bytes)` currently in `history/objects/`.
    pub fn list_all(&self) -> Result<Vec<(String, u64)>> {
        let mut out = Vec::new();
        if !self.objects_dir.is_dir() {
            return Ok(out);
        }
        for shard in fs::read_dir(&self.objects_dir)? {
            let shard = shard?;
            let shard_name = shard.file_name();
            let Some(prefix) = shard_name.to_str() else {
                continue;
            };
            if prefix.len() != 2 || !shard.path().is_dir() {
                continue;
            }
            for entry in fs::read_dir(shard.path())? {
                let entry = entry?;
                let meta = entry.metadata()?;
                if !meta.is_file() {
                    continue;
                }
                if let Some(name) = entry.file_name().to_str()
                    && let Some(rest) = name.strip_suffix(".gz")
                    && rest.len() == 62
                {
                    out.push((format!("{prefix}{rest}"), meta.len()));
                }
            }
        }
        Ok(out)
    }
}

/// One file transition recorded inside a 2PC `PendingOp`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingFileChange {
    pub rel_path: String,
    pub record_kind: Option<RecordKind>,
    pub record_id: Option<String>,
    pub op_kind: ChangeOpKind,
    pub before_exists: bool,
    pub before_sha256: Option<String>,
    pub after_exists: bool,
    pub after_sha256: Option<String>,
    pub before_meta: Option<PageMetaSnapshot>,
    pub after_meta: Option<PageMetaSnapshot>,
    /// Internal vault metadata files (like `.memivy/raw-overrides.json`) participate in
    /// atomic 2PC rollback/rollforward without being recorded as user-facing `op_changes`
    /// that would block unrelated future undos.
    #[serde(default)]
    pub internal_meta: bool,
}

/// Serializable 2PC commit journal entry persisted in `state.db.pending_ops`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingOp {
    pub op_id: String,
    pub request_id: String,
    pub fingerprint_hex: String,
    pub batch_id: Option<String>,
    pub turn_id: Option<String>,
    pub actor: OpActor,
    pub action: OpAction,
    pub summary: String,
    pub raw_ids: Vec<String>,
    pub consume_draft_key: Option<String>,
    pub clear_compile_error_raw_ids: Vec<String>,
    pub mark_undone_op_id: Option<String>,
    pub created_at: i64,
    pub changes: Vec<PendingFileChange>,
}

/// Prepared file write passed to [`commit_2pc`].
#[derive(Clone, Debug)]
pub struct PreparedFileWrite {
    pub rel_path: String,
    pub record_kind: Option<RecordKind>,
    pub record_id: Option<String>,
    pub op_kind: ChangeOpKind,
    pub before_bytes: Option<Vec<u8>>,
    pub after_bytes: Option<Vec<u8>>,
    pub before_meta: Option<PageMetaSnapshot>,
    pub after_meta: Option<PageMetaSnapshot>,
    pub internal_meta: bool,
}

/// Input bundle for [`commit_2pc`].
pub struct CommitPlan {
    pub request_id: String,
    pub fingerprint: Vec<u8>,
    pub batch_id: Option<String>,
    pub turn_id: Option<String>,
    pub actor: OpActor,
    pub action: OpAction,
    pub summary: String,
    pub raw_ids: Vec<String>,
    pub consume_draft_key: Option<String>,
    pub clear_compile_error_raw_ids: Vec<String>,
    pub mark_undone_op_id: Option<String>,
    pub files: Vec<PreparedFileWrite>,
}

/// Execute a crash-safe 2-phase atomic multi-file commit under an already-held `write.lock`.
/// Returns the durable `OpReceipt`.
pub fn commit_2pc(
    vault_root: &Path,
    state_db: &StateDb,
    blobs: &BlobStore,
    plan: CommitPlan,
) -> Result<OpReceipt> {
    // 1. Idempotency check by request_id.
    if let Some((existing, old_fp)) = state_db.read_op_by_request_id(&plan.request_id)? {
        if old_fp != plan.fingerprint {
            return Err(VaultError::RequestConflict);
        }
        return Ok(existing);
    }

    let op_id = Uuid::new_v4().to_string();
    let created_at = now_ms();

    // 2. Store all before/after blobs to content-addressed gzip store (`fsync`ed).
    let mut pending_changes = Vec::with_capacity(plan.files.len());
    for file in &plan.files {
        let before_sha256 = match &file.before_bytes {
            Some(bytes) => Some(blobs.put(bytes)?),
            None => None,
        };
        let after_sha256 = match &file.after_bytes {
            Some(bytes) => Some(blobs.put(bytes)?),
            None => None,
        };
        pending_changes.push(PendingFileChange {
            rel_path: file.rel_path.clone(),
            record_kind: file.record_kind,
            record_id: file.record_id.clone(),
            op_kind: file.op_kind,
            before_exists: file.before_bytes.is_some(),
            before_sha256,
            after_exists: file.after_bytes.is_some(),
            after_sha256,
            before_meta: file.before_meta.clone(),
            after_meta: file.after_meta.clone(),
            internal_meta: file.internal_meta,
        });
    }

    let pending = PendingOp {
        op_id: op_id.clone(),
        request_id: plan.request_id.clone(),
        fingerprint_hex: hex::encode(&plan.fingerprint),
        batch_id: plan.batch_id.clone(),
        turn_id: plan.turn_id.clone(),
        actor: plan.actor,
        action: plan.action,
        summary: plan.summary.clone(),
        raw_ids: plan.raw_ids.clone(),
        consume_draft_key: plan.consume_draft_key.clone(),
        clear_compile_error_raw_ids: plan.clear_compile_error_raw_ids.clone(),
        mark_undone_op_id: plan.mark_undone_op_id.clone(),
        created_at,
        changes: pending_changes,
    };

    // 3. Persist Phase-1 journal row in `state.db.pending_ops`.
    {
        let payload_json = serde_json::to_string(&pending).map_err(|_| VaultError::Invalid)?;
        let mut db = state_db.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO pending_ops(op_id, payload_json, created_at) VALUES(?1, ?2, ?3)",
            params![pending.op_id, payload_json, pending.created_at],
        )?;
        tx.commit()?;
    }

    // 4. Apply all file system transitions atomically (`temp -> fsync -> rename`).
    // If ANY write/remove fails mid-commit, roll back already-written files and clear `pending_ops`
    // immediately so the running process never leaks partial disk state or a stuck journal row!
    let mut applied_indices: Vec<usize> = Vec::with_capacity(plan.files.len());
    for (idx, file) in plan.files.iter().enumerate() {
        let step_result: Result<()> = (|| {
            let abs = safe_vault_join(vault_root, &file.rel_path)?;
            match &file.after_bytes {
                Some(bytes) => {
                    write_atomic(&abs, bytes, None)?;
                }
                None => match fs::remove_file(&abs) {
                    Ok(()) => {
                        if let Some(parent) = abs.parent() {
                            let _ = crate::fs_util::sync_dir(parent);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                },
            }
            Ok(())
        })();
        match step_result {
            Ok(()) => applied_indices.push(idx),
            Err(err) => {
                for prev_idx in applied_indices.into_iter().rev() {
                    let prev = &plan.files[prev_idx];
                    if let Ok(abs) = safe_vault_join(vault_root, &prev.rel_path) {
                        match &prev.before_bytes {
                            Some(orig) => {
                                let _ = write_atomic(&abs, orig, None);
                            }
                            None => {
                                let _ = fs::remove_file(&abs);
                            }
                        }
                    }
                }
                if let Ok(db) = state_db.connect() {
                    let _ = db.execute("DELETE FROM pending_ops WHERE op_id=?1", [&pending.op_id]);
                }
                return Err(err);
            }
        }
    }

    // 5. Phase-2 finalize inside `state.db`: move `pending_ops` -> `ops` + `op_changes`.
    finalize_pending_op(state_db, &pending)
}

/// Persist a completed `PendingOp` into `ops` + `op_changes` and remove `pending_ops`.
pub fn finalize_pending_op(state_db: &StateDb, pending: &PendingOp) -> Result<OpReceipt> {
    let fingerprint = hex::decode(&pending.fingerprint_hex).map_err(|_| VaultError::Integrity)?;
    let touched_paths: Vec<String> = pending
        .changes
        .iter()
        .filter(|c| !c.internal_meta)
        .map(|c| c.rel_path.clone())
        .collect();
    let trash_artifacts: Vec<String> = pending
        .changes
        .iter()
        .filter(|c| c.internal_meta && c.after_exists && c.rel_path.starts_with(".trash/"))
        .map(|c| c.rel_path.clone())
        .collect();
    let raw_ids_json = serde_json::to_string(&pending.raw_ids).map_err(|_| VaultError::Invalid)?;
    let touched_json = serde_json::to_string(&touched_paths).map_err(|_| VaultError::Invalid)?;
    let trash_artifacts_json =
        serde_json::to_string(&trash_artifacts).map_err(|_| VaultError::Invalid)?;

    let mut db = state_db.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR IGNORE INTO ops(op_id, request_id, fingerprint, batch_id, turn_id, actor, action, status, summary, raw_ids_json, touched_paths_json, trash_artifacts_json, created_at, undone_by_op_id)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 'applied', ?8, ?9, ?10, ?11, ?12, NULL)",
        params![
            pending.op_id,
            pending.request_id,
            fingerprint,
            pending.batch_id,
            pending.turn_id,
            pending.actor.as_str(),
            pending.action.as_str(),
            pending.summary,
            raw_ids_json,
            touched_json,
            trash_artifacts_json,
            pending.created_at
        ],
    )?;
    for (seq, ch) in pending
        .changes
        .iter()
        .filter(|c| !c.internal_meta)
        .enumerate()
    {
        let record_kind = ch.record_kind.map(|k| match k {
            RecordKind::Wiki => "wiki",
            RecordKind::Raw => "raw",
        });
        let before_meta_json = ch
            .before_meta
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| VaultError::Invalid)?;
        let after_meta_json = ch
            .after_meta
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| VaultError::Invalid)?;
        tx.execute(
            "INSERT OR IGNORE INTO op_changes(op_id, seq, rel_path, record_kind, record_id, op_kind, before_exists, before_sha256, after_exists, after_sha256, before_meta_json, after_meta_json, blob_pruned)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0)",
            params![
                pending.op_id,
                seq as i64,
                ch.rel_path,
                record_kind,
                ch.record_id,
                ch.op_kind.as_str(),
                i64::from(ch.before_exists),
                ch.before_sha256,
                i64::from(ch.after_exists),
                ch.after_sha256,
                before_meta_json,
                after_meta_json
            ],
        )?;
    }
    if let Some(draft_key) = &pending.consume_draft_key {
        tx.execute("DELETE FROM workspace_drafts WHERE key=?1", [draft_key])?;
    }
    for raw_id in &pending.clear_compile_error_raw_ids {
        tx.execute("DELETE FROM raw_compile_errors WHERE raw_id=?1", [raw_id])?;
    }
    if let Some(undone_op) = &pending.mark_undone_op_id {
        tx.execute(
            "UPDATE ops SET status='undone', undone_by_op_id=?1 WHERE op_id=?2",
            params![pending.op_id, undone_op],
        )?;
    }
    tx.execute("DELETE FROM pending_ops WHERE op_id=?1", [&pending.op_id])?;
    tx.commit()?;

    Ok(OpReceipt {
        op_id: pending.op_id.clone(),
        request_id: pending.request_id.clone(),
        batch_id: pending.batch_id.clone(),
        turn_id: pending.turn_id.clone(),
        actor: pending.actor,
        action: pending.action,
        status: OpStatus::Applied,
        summary: pending.summary.clone(),
        raw_ids: pending.raw_ids.clone(),
        touched_paths,
        created_at: pending.created_at,
    })
}

/// Recover any interrupted 2PC commit left in `state.db.pending_ops` on startup.
/// Returns `(rolled_forward, rolled_back)` counts.
pub fn recover_pending_ops(
    vault_root: &Path,
    state_db: &StateDb,
    blobs: &BlobStore,
) -> Result<(usize, usize)> {
    let pendings: Vec<PendingOp> = {
        let db = state_db.connect()?;
        let mut stmt =
            db.prepare("SELECT payload_json FROM pending_ops ORDER BY created_at ASC, op_id ASC")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|j| serde_json::from_str::<PendingOp>(&j).map_err(|_| VaultError::Integrity))
            .collect::<Result<Vec<_>>>()?
    };

    let mut rolled_forward = 0usize;
    let mut rolled_back = 0usize;

    for pending in pendings {
        let mut all_match_after = true;
        for ch in &pending.changes {
            let abs = safe_vault_join(vault_root, &ch.rel_path)?;
            let on_disk = read_disk_hash_if_present(&abs)?;
            let matches = match (ch.after_exists, &ch.after_sha256, on_disk) {
                (false, _, None) => true,
                (true, Some(expected), Some(actual)) => actual == *expected,
                _ => false,
            };
            if !matches {
                all_match_after = false;
                break;
            }
        }

        if all_match_after {
            finalize_pending_op(state_db, &pending)?;
            rolled_forward += 1;
        } else {
            // Roll back every file to its pre-commit state using content-addressed blobs.
            for ch in &pending.changes {
                let abs = safe_vault_join(vault_root, &ch.rel_path)?;
                if ch.before_exists {
                    let Some(before_hash) = &ch.before_sha256 else {
                        return Err(VaultError::Integrity);
                    };
                    let Some(bytes) = blobs.get(before_hash)? else {
                        return Err(VaultError::Integrity);
                    };
                    write_atomic(&abs, &bytes, None)?;
                } else {
                    match fs::remove_file(&abs) {
                        Ok(()) => {
                            if let Some(parent) = abs.parent() {
                                let _ = crate::fs_util::sync_dir(parent);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            let db = state_db.connect()?;
            db.execute("DELETE FROM pending_ops WHERE op_id=?1", [&pending.op_id])?;
            rolled_back += 1;
        }
    }

    Ok((rolled_forward, rolled_back))
}

/// Input describing a detected external edit snapshot for `record_external_snapshot`.
#[derive(Clone, Debug)]
pub struct ExternalSnapshotInput {
    pub rel_path: String,
    pub page_id: String,
    pub before_sha256: Option<String>,
    pub after_bytes: Vec<u8>,
    pub before_meta: Option<PageMetaSnapshot>,
    pub after_meta: Option<PageMetaSnapshot>,
}

/// Record a lightweight external edit snapshot in `state.db` + `history/objects/` when
/// the watcher/sync detects that a tracked `wiki/` file changed outside Memivy.
pub fn record_external_snapshot(
    state_db: &StateDb,
    blobs: &BlobStore,
    input: &ExternalSnapshotInput,
) -> Result<()> {
    let after_sha256 = blobs.put(&input.after_bytes)?;
    let op_id = Uuid::new_v4().to_string();
    let request_id = format!("external-{op_id}");
    let created_at = now_ms();
    let fp = crate::fs_util::sha256_bytes(format!("{}:{after_sha256}", input.rel_path).as_bytes())
        .to_vec();
    let touched_json =
        serde_json::to_string(&vec![&input.rel_path]).map_err(|_| VaultError::Invalid)?;
    let before_meta_json = input
        .before_meta
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| VaultError::Invalid)?;
    let after_meta_json = input
        .after_meta
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| VaultError::Invalid)?;
    let op_kind = if input.before_sha256.is_some() {
        ChangeOpKind::Update
    } else {
        ChangeOpKind::Create
    };

    let mut db = state_db.connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO ops(op_id, request_id, fingerprint, batch_id, turn_id, actor, action, status, summary, raw_ids_json, touched_paths_json, created_at, undone_by_op_id)
         VALUES(?1, ?2, ?3, NULL, NULL, 'external', 'edit', 'applied', 'External edit detected', '[]', ?4, ?5, NULL)",
        params![op_id, request_id, fp, touched_json, created_at],
    )?;
    tx.execute(
        "INSERT INTO op_changes(op_id, seq, rel_path, record_kind, record_id, op_kind, before_exists, before_sha256, after_exists, after_sha256, before_meta_json, after_meta_json, blob_pruned)
         VALUES(?1, 0, ?2, 'wiki', ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, 0)",
        params![
            op_id,
            input.rel_path,
            input.page_id,
            op_kind.as_str(),
            i64::from(input.before_sha256.is_some()),
            input.before_sha256,
            after_sha256,
            before_meta_json,
            after_meta_json
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Load detailed `ChangeEntry` diffs (meta + body + `blob_pruned`) for an operation.
pub fn load_change_entries(
    state_db: &StateDb,
    blobs: &BlobStore,
    op_id: &str,
) -> Result<Vec<ChangeEntry>> {
    let db = state_db.connect()?;
    let mut stmt = db.prepare(
        "SELECT rel_path, record_kind, record_id, op_kind, before_exists, before_sha256, after_exists, after_sha256, before_meta_json, after_meta_json, blob_pruned
         FROM op_changes WHERE op_id=?1 ORDER BY seq ASC",
    )?;
    let rows = stmt.query_map([op_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, i64>(4)? != 0,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, i64>(6)? != 0,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, Option<String>>(8)?,
            r.get::<_, Option<String>>(9)?,
            r.get::<_, i64>(10)? != 0,
        ))
    })?;

    let mut entries = Vec::new();
    for row in rows {
        let (
            rel_path,
            record_kind,
            record_id,
            op_kind_s,
            before_exists,
            before_sha256,
            after_exists,
            after_sha256,
            before_meta_json,
            after_meta_json,
            mut blob_pruned,
        ) = row?;

        let record_key = match (record_kind.as_deref(), record_id) {
            (Some("wiki"), Some(id)) => Some(RecordKey {
                kind: RecordKind::Wiki,
                id,
                rel_path: rel_path.clone(),
            }),
            (Some("raw"), Some(id)) => Some(RecordKey {
                kind: RecordKind::Raw,
                id,
                rel_path: rel_path.clone(),
            }),
            _ => None,
        };
        let before_meta = before_meta_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<PageMetaSnapshot>(j).ok());
        let after_meta = after_meta_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<PageMetaSnapshot>(j).ok());

        let before_body = if before_exists {
            if let Some(h) = &before_sha256 {
                match blobs.get(h)? {
                    Some(bytes) => Some(extract_body_from_blob(&bytes)),
                    None => {
                        blob_pruned = true;
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        let after_body = if after_exists {
            if let Some(h) = &after_sha256 {
                match blobs.get(h)? {
                    Some(bytes) => Some(extract_body_from_blob(&bytes)),
                    None => {
                        blob_pruned = true;
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        entries.push(ChangeEntry {
            rel_path,
            record_key,
            op: ChangeOpKind::parse(&op_kind_s).unwrap_or(ChangeOpKind::Update),
            before_sha256,
            after_sha256,
            before_meta,
            after_meta,
            before_body,
            after_body,
            blob_pruned,
        });
    }
    Ok(entries)
}

fn extract_body_from_blob(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    frontmatter::split_frontmatter(&text).body.to_owned()
}

/// Execute atomic all-or-nothing 1-click Undo for `op_id` under an already-held `write.lock`.
/// Checks ALL 6 `UndoConflictReason` variants before mutating anything.
/// - For Ingest ops, atomically writes all associated `raw_ids` (including Finder-dropped raws
///   resolved via `resolve_raw_path`) into `.memivy/raw-overrides.json` as `status: "undone"`
///   in the same 2PC commit so auto-compile NEVER loops.
/// - For Trash / MergeArchive ops, atomically removes created `.trash/` artifacts so no orphan
///   sidecars remain in `.trash/`.
pub fn undo_op<F>(
    vault_root: &Path,
    state_db: &StateDb,
    blobs: &BlobStore,
    op_id: &str,
    resolve_raw_path: F,
) -> Result<UndoResult>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(orig_op) = state_db.read_op_receipt(op_id)? else {
        return Err(VaultError::Unavailable);
    };
    if orig_op.status != OpStatus::Applied || orig_op.action == OpAction::Undo {
        return Err(VaultError::Conflict);
    }

    let raw_changes: Vec<StoredChangeRow> = {
        let db = state_db.connect()?;
        let mut stmt = db.prepare(
            "SELECT rel_path, record_kind, record_id, op_kind, before_exists, before_sha256, after_exists, after_sha256, before_meta_json, after_meta_json, blob_pruned
             FROM op_changes WHERE op_id=?1 ORDER BY seq ASC",
        )?;
        stmt.query_map([op_id], |r| {
            Ok(StoredChangeRow {
                rel_path: r.get(0)?,
                record_kind: r.get(1)?,
                record_id: r.get(2)?,
                op_kind: r.get(3)?,
                before_exists: r.get::<_, i64>(4)? != 0,
                before_sha256: r.get(5)?,
                after_exists: r.get::<_, i64>(6)? != 0,
                after_sha256: r.get(7)?,
                before_meta_json: r.get(8)?,
                after_meta_json: r.get(9)?,
                blob_pruned: r.get::<_, i64>(10)? != 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut conflicts = Vec::new();
    let mut prepared_files = Vec::new();

    // Check EVERY file before touching disk (all-or-nothing!).
    for ch in &raw_changes {
        let record_key = match (ch.record_kind.as_deref(), ch.record_id.as_deref()) {
            (Some("wiki"), Some(id)) => Some(RecordKey {
                kind: RecordKind::Wiki,
                id: id.to_owned(),
                rel_path: ch.rel_path.clone(),
            }),
            (Some("raw"), Some(id)) => Some(RecordKey {
                kind: RecordKind::Raw,
                id: id.to_owned(),
                rel_path: ch.rel_path.clone(),
            }),
            _ => None,
        };
        let title = ch
            .after_meta_json
            .as_deref()
            .or(ch.before_meta_json.as_deref())
            .and_then(|j| serde_json::from_str::<PageMetaSnapshot>(j).ok())
            .map(|m| m.title)
            .unwrap_or_else(|| ch.rel_path.clone());

        // 1. Check blob availability if restoring previous content.
        let restore_bytes = if ch.before_exists {
            if ch.blob_pruned {
                conflicts.push(UndoConflict {
                    rel_path: ch.rel_path.clone(),
                    record_key,
                    title,
                    reason: UndoConflictReason::BlobPruned,
                });
                continue;
            }
            match ch
                .before_sha256
                .as_deref()
                .map(|h| blobs.get(h))
                .transpose()?
                .flatten()
            {
                Some(bytes) => Some(bytes),
                None => {
                    conflicts.push(UndoConflict {
                        rel_path: ch.rel_path.clone(),
                        record_key,
                        title,
                        reason: UndoConflictReason::BlobPruned,
                    });
                    continue;
                }
            }
        } else {
            None
        };

        // 2. Check active unsaved UI draft on this page.
        if state_db.has_conflicting_draft(&ch.rel_path, ch.record_id.as_deref(), None)? {
            conflicts.push(UndoConflict {
                rel_path: ch.rel_path.clone(),
                record_key,
                title,
                reason: UndoConflictReason::DraftActive,
            });
            continue;
        }

        // 3. Check macOS iCloud dataless status BEFORE reading disk bytes.
        let abs = safe_vault_join(vault_root, &ch.rel_path)?;
        if is_path_evicted_in_icloud(&abs) {
            conflicts.push(UndoConflict {
                rel_path: ch.rel_path.clone(),
                record_key,
                title,
                reason: UndoConflictReason::IcloudDataless,
            });
            continue;
        }

        // 4. Verify current disk state matches `after` state of the op being undone.
        let disk_bytes = match fs::symlink_metadata(&abs) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(VaultError::Invalid);
                }
                if is_dataless(&meta) {
                    conflicts.push(UndoConflict {
                        rel_path: ch.rel_path.clone(),
                        record_key,
                        title,
                        reason: UndoConflictReason::IcloudDataless,
                    });
                    continue;
                }
                Some(fs::read(&abs)?)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };

        match (ch.after_exists, &ch.after_sha256, &disk_bytes) {
            (true, Some(expected), Some(actual_bytes)) => {
                let actual_hash = sha256_hex(actual_bytes);
                if actual_hash != *expected {
                    let is_internal = state_db.is_known_internal_after_hash(
                        &ch.rel_path,
                        &actual_hash,
                        orig_op.created_at,
                    )?;
                    conflicts.push(UndoConflict {
                        rel_path: ch.rel_path.clone(),
                        record_key,
                        title,
                        reason: if is_internal {
                            UndoConflictReason::NewerEdit
                        } else {
                            UndoConflictReason::ExternalEdit
                        },
                    });
                    continue;
                }
            }
            (true, _, None) => {
                conflicts.push(UndoConflict {
                    rel_path: ch.rel_path.clone(),
                    record_key,
                    title,
                    reason: UndoConflictReason::Deleted,
                });
                continue;
            }
            (false, _, Some(actual_bytes)) => {
                let actual_hash = sha256_hex(actual_bytes);
                let is_internal = state_db.is_known_internal_after_hash(
                    &ch.rel_path,
                    &actual_hash,
                    orig_op.created_at,
                )?;
                conflicts.push(UndoConflict {
                    rel_path: ch.rel_path.clone(),
                    record_key,
                    title,
                    reason: if is_internal {
                        UndoConflictReason::NewerEdit
                    } else {
                        UndoConflictReason::ExternalEdit
                    },
                });
                continue;
            }
            (false, _, None) => {}
            _ => {
                conflicts.push(UndoConflict {
                    rel_path: ch.rel_path.clone(),
                    record_key,
                    title,
                    reason: UndoConflictReason::ExternalEdit,
                });
                continue;
            }
        }

        let before_meta = ch
            .after_meta_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<PageMetaSnapshot>(j).ok());
        let after_meta = ch
            .before_meta_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<PageMetaSnapshot>(j).ok());

        prepared_files.push(PreparedFileWrite {
            rel_path: ch.rel_path.clone(),
            record_kind: record_key.as_ref().map(|k| k.kind),
            record_id: ch.record_id.clone(),
            op_kind: if restore_bytes.is_some() {
                ChangeOpKind::Restore
            } else {
                ChangeOpKind::Trash
            },
            before_bytes: disk_bytes,
            after_bytes: restore_bytes,
            before_meta,
            after_meta,
            internal_meta: false,
        });
    }

    if !conflicts.is_empty() {
        return Ok(UndoResult {
            receipt: None,
            conflicts,
        });
    }

    // Critical anti-loop rule: undoing an Ingest atomically records its raw_ids in
    // `.memivy/raw-overrides.json` as `status: "undone"` inside the exact same 2PC commit!
    // Resolves via `resolve_raw_path` first so Finder-dropped `raw/*.md` files work too.
    if orig_op.action == OpAction::Ingest && !orig_op.raw_ids.is_empty() {
        let overrides_path = vault_root.join(RAW_OVERRIDES_REL);
        let before_overrides = fs::read(&overrides_path).ok();
        let mut overrides = layout::load_raw_overrides(vault_root)?;
        let ts = Local::now().to_rfc3339();
        for raw_id in &orig_op.raw_ids {
            let resolved =
                resolve_raw_path(raw_id).or_else(|| layout::raw_rel_path_from_id(raw_id).ok());
            if let Some(raw_rel) = resolved {
                overrides.entries.insert(
                    raw_rel,
                    RawOverrideEntry {
                        status: RawOverrideStatus::Undone,
                        reason: "undone".into(),
                        undone_op_id: Some(orig_op.op_id.clone()),
                        at: ts.clone(),
                    },
                );
            }
        }
        let after_overrides = layout::serialize_raw_overrides(&overrides)?;
        prepared_files.push(PreparedFileWrite {
            rel_path: RAW_OVERRIDES_REL.into(),
            record_kind: None,
            record_id: None,
            op_kind: ChangeOpKind::MetaOnly,
            before_bytes: before_overrides,
            after_bytes: Some(after_overrides),
            before_meta: None,
            after_meta: None,
            internal_meta: true,
        });
    }

    // Atomically clean up any `.trash/` file + sidecar created by this `Trash` or `MergeArchive`
    // op so undone items never leave orphan `.trash/` entries behind!
    for trash_rel in state_db.read_op_trash_artifacts(op_id)? {
        if trash_rel.starts_with(".trash/")
            && let Ok(abs) = safe_vault_join(vault_root, &trash_rel)
            && abs.is_file()
        {
            let before_trash = fs::read(&abs).ok();
            prepared_files.push(PreparedFileWrite {
                rel_path: trash_rel,
                record_kind: None,
                record_id: None,
                op_kind: ChangeOpKind::Trash,
                before_bytes: before_trash,
                after_bytes: None,
                before_meta: None,
                after_meta: None,
                internal_meta: true,
            });
        }
    }

    let req_id = format!("undo-{}", orig_op.op_id);
    let fp = crate::fs_util::sha256_bytes(req_id.as_bytes()).to_vec();
    let receipt = commit_2pc(
        vault_root,
        state_db,
        blobs,
        CommitPlan {
            request_id: req_id,
            fingerprint: fp,
            batch_id: orig_op.batch_id.clone(),
            turn_id: orig_op.turn_id.clone(),
            actor: OpActor::User,
            action: OpAction::Undo,
            summary: format!("Undo: {}", orig_op.summary),
            raw_ids: orig_op.raw_ids.clone(),
            consume_draft_key: None,
            clear_compile_error_raw_ids: Vec::new(),
            mark_undone_op_id: Some(orig_op.op_id.clone()),
            files: prepared_files,
        },
    )?;

    Ok(UndoResult {
        receipt: Some(receipt),
        conflicts: Vec::new(),
    })
}

/// Run lazy retention GC when `history/objects/` exceeds `max_bytes`.
/// Always retains:
/// - blobs referenced by `pending_ops`
/// - blobs referenced by ops newer than `retention_days`
/// - blobs referenced by the latest `min_recent_ops` applied ops
/// - blobs referenced by the latest `min_versions_per_page` changes per `rel_path`
///
/// Marks pruned rows `op_changes.blob_pruned = 1` in `state.db`.
/// Returns number of deleted object blobs.
pub fn run_gc_with_policy(
    state_db: &StateDb,
    blobs: &BlobStore,
    max_bytes: u64,
    retention_days: u64,
    min_versions_per_page: usize,
    min_recent_ops: usize,
) -> Result<usize> {
    let all_objects = blobs.list_all()?;
    let total_bytes: u64 = all_objects.iter().map(|(_, sz)| *sz).sum();
    if total_bytes <= max_bytes {
        return Ok(0);
    }

    let cutoff_ms = now_ms().saturating_sub((retention_days as i64) * 86_400_000);
    let mut keep: HashSet<String> = HashSet::new();

    let db = state_db.connect()?;
    // 1. Keep every hash referenced by pending_ops.
    {
        let mut stmt = db.prepare("SELECT payload_json FROM pending_ops")?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            if let Ok(p) = serde_json::from_str::<PendingOp>(&row?) {
                for ch in p.changes {
                    if let Some(h) = ch.before_sha256 {
                        keep.insert(h);
                    }
                    if let Some(h) = ch.after_sha256 {
                        keep.insert(h);
                    }
                }
            }
        }
    }

    // 2. Keep hashes from recent non-undone ops (min_recent_ops) & retention window.
    let mut recent_applied_ops: HashSet<String> = HashSet::new();
    {
        let mut stmt = db.prepare(
            "SELECT op_id FROM ops WHERE status='applied' ORDER BY created_at DESC, op_id DESC LIMIT ?1",
        )?;
        for row in stmt.query_map([min_recent_ops as i64], |r| r.get::<_, String>(0))? {
            recent_applied_ops.insert(row?);
        }
    }

    // 3. Walk all op_changes ordered newest-first, keeping top `min_versions_per_page` per rel_path.
    let mut per_path_counts: HashMap<String, usize> = HashMap::new();
    {
        let mut stmt = db.prepare(
            "SELECT o.op_id, o.created_at, c.rel_path, c.before_sha256, c.after_sha256
             FROM op_changes c JOIN ops o ON o.op_id = c.op_id
             ORDER BY o.created_at DESC, o.op_id DESC, c.seq DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in rows {
            let (op_id, created_at, rel_path, before_h, after_h) = row?;
            let count = per_path_counts.entry(rel_path).or_insert(0);
            let retain = created_at >= cutoff_ms
                || recent_applied_ops.contains(&op_id)
                || *count < min_versions_per_page;
            *count += 1;
            if retain {
                if let Some(h) = before_h {
                    keep.insert(h);
                }
                if let Some(h) = after_h {
                    keep.insert(h);
                }
            }
        }
    }

    let mut deleted_hashes = Vec::new();
    for (hash, _) in all_objects {
        if !keep.contains(&hash) && blobs.delete(&hash)? {
            deleted_hashes.push(hash);
        }
    }

    if !deleted_hashes.is_empty() {
        let mut db = state_db.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for hash in &deleted_hashes {
            tx.execute(
                "UPDATE op_changes SET blob_pruned=1 WHERE before_sha256=?1 OR after_sha256=?1",
                [hash],
            )?;
        }
        tx.commit()?;
    }

    Ok(deleted_hashes.len())
}

/// Purge history blobs exclusively belonging to permanently erased paths (Empty Trash privacy).
/// Never deletes blobs or marks `blob_pruned=1` on paths/hashes still active in the Vault.
pub fn purge_erased_paths_blobs(
    state_db: &StateDb,
    blobs: &BlobStore,
    erased_paths: &[String],
    active_rel_paths: &HashSet<String>,
    active_surviving_hashes: &HashSet<String>,
) -> Result<usize> {
    let erased_set: HashSet<&str> = erased_paths
        .iter()
        .filter(|p| !active_rel_paths.contains(*p))
        .map(String::as_str)
        .collect();
    if erased_set.is_empty() {
        return Ok(0);
    }
    let db = state_db.connect()?;
    let mut candidate_hashes: HashSet<String> = HashSet::new();
    let mut kept_hashes: HashSet<String> = active_surviving_hashes.clone();

    let mut stmt = db.prepare("SELECT rel_path, before_sha256, after_sha256 FROM op_changes")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })?;
    for row in rows {
        let (path, before_h, after_h) = row?;
        let target = if erased_set.contains(path.as_str()) {
            &mut candidate_hashes
        } else {
            &mut kept_hashes
        };
        if let Some(h) = before_h {
            target.insert(h);
        }
        if let Some(h) = after_h {
            target.insert(h);
        }
    }

    let mut deleted = Vec::new();
    for hash in candidate_hashes {
        if !kept_hashes.contains(&hash) && blobs.delete(&hash)? {
            deleted.push(hash);
        }
    }

    if !deleted.is_empty() {
        let mut db = state_db.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for hash in &deleted {
            tx.execute(
                "UPDATE op_changes SET blob_pruned=1 WHERE before_sha256=?1 OR after_sha256=?1",
                [hash],
            )?;
        }
        tx.commit()?;
    }
    Ok(deleted.len())
}

fn read_disk_hash_if_present(abs: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(abs) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(VaultError::Invalid);
            }
            if is_dataless(&meta) {
                return Err(VaultError::CloudFileUnavailable);
            }
            Ok(Some(sha256_hex(&fs::read(abs)?)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

struct StoredChangeRow {
    rel_path: String,
    record_kind: Option<String>,
    record_id: Option<String>,
    #[allow(dead_code)]
    op_kind: String,
    before_exists: bool,
    before_sha256: Option<String>,
    after_exists: bool,
    after_sha256: Option<String>,
    before_meta_json: Option<String>,
    after_meta_json: Option<String>,
    blob_pruned: bool,
}
