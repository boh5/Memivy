//! Portable Vault `.zip` snapshot export and crash-safe restore.
//!
//! Scope (Final Canonical Contract #13):
//! - Packs ONLY portable Vault contents: `raw/`, `wiki/`, `index.md`, `.memivy/`.
//! - Excludes `.trash/`, `models.json`/credentials, `cache.db`, `state.db`, and lock files.
//! - Rejects zip-slip (`..`, absolute paths, backslashes), symlinks, unexpected roots,
//!   and zip bombs (>512 MiB or >50,000 entries).
//! - Always backs up the current Vault to `<app_dir>/recovery/before-restore-<ts>.zip`
//!   BEFORE replacing any files.
use super::{
    layout::{INDEX_REL, VAULT_META_REL},
    types::*,
};
use crate::fs_util::{
    ensure_private_dir, is_dataless, is_ignored_fs_entry, normalize_nfc, normalize_rel_path,
    sync_dir,
};
use chrono::Local;
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

const MAX_ZIP_FILES: usize = 50_000;
const MAX_ZIP_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB

/// Export portable Vault snapshot (`raw/`, `wiki/`, `index.md`, `.memivy/`) atomically to `target_zip`.
/// Fails with `CloudFileUnavailable` if any source file is evicted (`SF_DATALESS`) so backups
/// are never silently incomplete.
pub fn export_vault_zip(
    vault_root: &Path,
    target_zip: &Path,
    allow_overwrite: bool,
) -> Result<VaultBackupInfo> {
    if !target_zip.is_absolute() {
        return Err(VaultError::Invalid);
    }
    if !allow_overwrite && (target_zip.exists() || fs::symlink_metadata(target_zip).is_ok()) {
        return Err(VaultError::DestinationExists);
    }
    let parent = target_zip.parent().ok_or(VaultError::Invalid)?;
    fs::create_dir_all(parent)?;

    let mut files_to_pack: Vec<(String, PathBuf)> = Vec::new();
    let index_abs = vault_root.join(INDEX_REL);
    if let Ok(meta) = fs::symlink_metadata(&index_abs)
        && meta.is_file()
        && !meta.file_type().is_symlink()
    {
        if is_dataless(&meta) {
            return Err(VaultError::CloudFileUnavailable);
        }
        files_to_pack.push((INDEX_REL.into(), index_abs));
    }
    for subdir in ["raw", "wiki", ".memivy"] {
        collect_exportable_files(vault_root, subdir, &mut files_to_pack)?;
    }
    files_to_pack.sort_by(|a, b| a.0.cmp(&b.0));

    let temp = tempfile::Builder::new()
        .prefix(".memivy-zip-")
        .tempfile_in(parent)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;

    let mut wiki_count = 0usize;
    let mut raw_count = 0usize;
    let mut total_bytes = 0u64;
    let total_files = files_to_pack.len();

    {
        let mut writer = ZipWriter::new(temp.as_file());
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (rel_path, abs_path) in &files_to_pack {
            let meta = fs::symlink_metadata(abs_path)?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            if is_dataless(&meta) {
                return Err(VaultError::CloudFileUnavailable);
            }
            let data = fs::read(abs_path)?;
            total_bytes = total_bytes.saturating_add(data.len() as u64);
            if rel_path.starts_with("wiki/") && !rel_path.starts_with("wiki/_index/") {
                wiki_count += 1;
            } else if rel_path.starts_with("raw/") {
                raw_count += 1;
            }
            writer
                .start_file(rel_path, opts)
                .map_err(|_| VaultError::Io)?;
            writer.write_all(&data)?;
        }
        writer.finish().map_err(|_| VaultError::Io)?;
    }
    temp.as_file().sync_all()?;

    if allow_overwrite {
        temp.persist(target_zip).map_err(|_| VaultError::Io)?;
    } else {
        temp.persist_noclobber(target_zip).map_err(|err| {
            if err.error.kind() == std::io::ErrorKind::AlreadyExists {
                VaultError::DestinationExists
            } else {
                VaultError::Io
            }
        })?;
    }
    sync_dir(parent)?;

    Ok(VaultBackupInfo {
        wiki_count,
        raw_count,
        total_files,
        total_bytes,
    })
}

/// Inspect and strictly validate a `.zip` Vault snapshot without extracting it.
pub fn inspect_vault_zip(zip_path: &Path) -> Result<VaultBackupInfo> {
    if !zip_path.is_absolute()
        || !fs::symlink_metadata(zip_path)
            .map(|m| m.is_file() && !m.file_type().is_symlink())
            .unwrap_or(false)
    {
        return Err(VaultError::Invalid);
    }
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file).map_err(|_| VaultError::Integrity)?;
    if archive.len() > MAX_ZIP_FILES {
        return Err(VaultError::ZipSlip);
    }

    let mut wiki_count = 0usize;
    let mut raw_count = 0usize;
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    let mut has_vault_structure = false;

    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|_| VaultError::Integrity)?;
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|m| (m & 0o170000) == 0o120000)
        {
            return Err(VaultError::ZipSlip);
        }
        if entry.is_dir() {
            continue;
        }
        let norm = validate_zip_entry_name(entry.name())?;
        total_bytes = total_bytes
            .checked_add(entry.size())
            .ok_or(VaultError::ZipSlip)?;
        if total_bytes > MAX_ZIP_UNCOMPRESSED_BYTES {
            return Err(VaultError::ZipSlip);
        }
        total_files += 1;
        if norm == VAULT_META_REL || norm == INDEX_REL {
            has_vault_structure = true;
        } else if norm.starts_with("wiki/") {
            has_vault_structure = true;
            if !norm.starts_with("wiki/_index/") {
                wiki_count += 1;
            }
        } else if norm.starts_with("raw/") {
            has_vault_structure = true;
            raw_count += 1;
        }
    }

    if !has_vault_structure {
        return Err(VaultError::Integrity);
    }

    Ok(VaultBackupInfo {
        wiki_count,
        raw_count,
        total_files,
        total_bytes,
    })
}

/// Safely restore a validated `.zip` Vault snapshot into `vault_root` under an already-held
/// exclusive `write.lock`.
/// 1. Validates archive completely (no zip-slip, no symlinks, size bounds).
/// 2. Extracts into a private staging directory (re-validating TOCTOU symlinks & entry count).
/// 3. Preserves `active_vault_id` inside restored `.memivy/vault-meta.json` (adopting the
///    backup's `collections`) so local `state.db`, `cache.db`, and `history/` never orphan!
/// 4. Backs up current Vault to `<app_dir>/recovery/before-restore-<ts>.zip`.
/// 5. Swaps `raw/`, `wiki/`, `index.md`, `.memivy/` atomically (rolling back if swap fails).
pub fn restore_vault_zip(
    app_dir: &Path,
    vault_root: &Path,
    active_vault_id: &str,
    zip_path: &Path,
) -> Result<VaultRestoreResult> {
    let info = inspect_vault_zip(zip_path)?;

    let recovery_dir = app_dir.join("recovery");
    ensure_private_dir(&recovery_dir)?;
    let ts = Local::now().format("%Y%m%d-%H%M%S");
    let pre_backup = recovery_dir.join(format!(
        "before-restore-{ts}-{}.zip",
        super::layout::random_crockford(6)
    ));
    export_vault_zip(vault_root, &pre_backup, false)?;

    let staging_parent = app_dir.join("staging");
    ensure_private_dir(&staging_parent)?;
    let staging = tempfile::tempdir_in(&staging_parent)?;

    // Extract archive safely into staging directory with TOCTOU symlink & byte-cap guards.
    {
        let file = File::open(zip_path)?;
        let mut archive = ZipArchive::new(file).map_err(|_| VaultError::Integrity)?;
        if archive.len() > MAX_ZIP_FILES {
            return Err(VaultError::ZipSlip);
        }
        let mut extracted_bytes = 0u64;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|_| VaultError::Integrity)?;
            if entry.is_symlink()
                || entry
                    .unix_mode()
                    .is_some_and(|m| (m & 0o170000) == 0o120000)
            {
                return Err(VaultError::ZipSlip);
            }
            if entry.is_dir() {
                continue;
            }
            let norm = validate_zip_entry_name(entry.name())?;
            let dest = staging.path().join(&norm);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut buf = Vec::new();
            let mut limited = (&mut entry).take(MAX_ZIP_UNCOMPRESSED_BYTES - extracted_bytes + 1);
            limited.read_to_end(&mut buf)?;
            extracted_bytes = extracted_bytes.saturating_add(buf.len() as u64);
            if extracted_bytes > MAX_ZIP_UNCOMPRESSED_BYTES {
                return Err(VaultError::ZipSlip);
            }
            crate::fs_util::write_atomic(&dest, &buf, None)?;
        }
    }

    // Ensure staging has all required base dirs and preserve the active `vault_id`.
    for sub in ["raw", "wiki", ".memivy"] {
        fs::create_dir_all(staging.path().join(sub))?;
    }
    let staged_meta_path = staging.path().join(VAULT_META_REL);
    let mut restored_meta = fs::read(&staged_meta_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<VaultMeta>(&b).ok())
        .unwrap_or(VaultMeta {
            schema: 1,
            vault_id: active_vault_id.to_owned(),
            collections: Vec::new(),
        });
    restored_meta.schema = 1;
    restored_meta.vault_id = active_vault_id.to_owned();
    let meta_bytes = super::layout::serialize_vault_meta(&restored_meta)?;
    crate::fs_util::write_atomic(&staged_meta_path, &meta_bytes, None)?;

    // Swap contents in `vault_root` cleanly (preserving existing `.trash/`).
    let rollback = tempfile::tempdir_in(&staging_parent)?;
    let swap_result: Result<()> = (|| {
        for sub in ["raw", "wiki", ".memivy"] {
            let live = vault_root.join(sub);
            let old_bak = rollback.path().join(sub);
            if live.exists() {
                move_dir_cross_fs(&live, &old_bak)?;
            }
            move_dir_cross_fs(&staging.path().join(sub), &live)?;
        }
        let live_idx = vault_root.join(INDEX_REL);
        let staged_idx = staging.path().join(INDEX_REL);
        if live_idx.exists() {
            let _ = fs::copy(&live_idx, rollback.path().join(INDEX_REL));
            let _ = fs::remove_file(&live_idx);
        }
        if staged_idx.is_file() {
            let data = fs::read(&staged_idx)?;
            crate::fs_util::write_atomic(&live_idx, &data, None)?;
        }
        Ok(())
    })();

    if let Err(err) = swap_result {
        // Best-effort rollback from `rollback` tempdir.
        for sub in ["raw", "wiki", ".memivy"] {
            let old_bak = rollback.path().join(sub);
            let live = vault_root.join(sub);
            if old_bak.exists() {
                let _ = fs::remove_dir_all(&live);
                let _ = move_dir_cross_fs(&old_bak, &live);
            }
        }
        let old_idx = rollback.path().join(INDEX_REL);
        if old_idx.is_file()
            && let Ok(bytes) = fs::read(&old_idx)
        {
            let _ = crate::fs_util::write_atomic(&vault_root.join(INDEX_REL), &bytes, None);
        }
        return Err(err);
    }

    Ok(VaultRestoreResult {
        restored: true,
        previous_backup: pre_backup,
        wiki_count: info.wiki_count,
        raw_count: info.raw_count,
    })
}

fn validate_zip_entry_name(raw_name: &str) -> Result<String> {
    if raw_name.starts_with('/') || raw_name.contains('\\') || raw_name.contains('\0') {
        return Err(VaultError::ZipSlip);
    }
    let norm = normalize_rel_path(raw_name).map_err(|_| VaultError::ZipSlip)?;
    let allowed = norm == INDEX_REL
        || norm.starts_with("raw/")
        || norm.starts_with("wiki/")
        || norm.starts_with(".memivy/");
    if !allowed {
        return Err(VaultError::ZipSlip);
    }
    Ok(norm)
}

fn collect_exportable_files(
    vault_root: &Path,
    subdir: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let root = vault_root.join(subdir);
    if !root.is_dir() || root.is_symlink() {
        return Ok(());
    }
    let mut stack = vec![(root, subdir.to_owned())];
    while let Some((dir, prefix)) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name_os = entry.file_name();
            let Some(name_raw) = name_os.to_str() else {
                continue;
            };
            if is_ignored_fs_entry(name_raw) {
                continue;
            }
            if subdir != ".memivy" && name_raw.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            let rel = format!("{prefix}/{}", normalize_nfc(name_raw));
            if meta.is_dir() {
                stack.push((path, rel));
            } else if meta.is_file() {
                out.push((rel, path));
            }
        }
    }
    Ok(())
}

/// Move directory (fast `fs::rename`, falling back to recursive copy+delete across filesystems).
pub(crate) fn move_dir_cross_fs(src: &Path, dst: &Path) -> Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_dir_recursive(src, dst)?;
    fs::remove_dir_all(src)?;
    Ok(())
}

pub(crate) fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if meta.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else if meta.is_file() {
            if is_dataless(&meta) {
                return Err(VaultError::CloudFileUnavailable);
            }
            let bytes = fs::read(&path)?;
            crate::fs_util::write_atomic(&target, &bytes, None)?;
        }
    }
    Ok(())
}
