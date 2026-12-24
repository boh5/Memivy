//! Shared local filesystem utilities: atomic I/O, private directories, file locks,
//! Unicode NFC path normalization, symlink guards, and macOS APFS dataless detection.
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path},
    time::{Duration, Instant},
};
use unicode_normalization::UnicodeNormalization;

/// BSD file flag set by macOS FPFS iCloud Drive on evicted (dataless) files.
pub const SF_DATALESS: u32 = 0x4000_0000;

/// Prefix for temporary files created during atomic writes inside a Vault.
pub const TEMP_FILE_PREFIX: &str = ".memivy-tmp-";

/// Compute lowercase hex-encoded SHA-256 of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Compute raw 32-byte SHA-256 digest of arbitrary bytes.
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Normalize a UTF-8 string to Unicode NFC (canonical composition).
pub fn normalize_nfc(input: &str) -> String {
    input.nfc().collect()
}

/// Canonical case-folded key for case-insensitive APFS collision checks.
pub fn norm_path_key(rel_path: &str) -> String {
    normalize_nfc(rel_path).to_lowercase()
}

/// Normalize and validate a vault-relative POSIX path.
/// Rejects absolute paths, parent traversal (`..`), current-dir (`.`), backslashes,
/// NUL/control characters, and empty segments.
pub fn normalize_rel_path(raw: &str) -> std::result::Result<String, &'static str> {
    let nfc = normalize_nfc(raw);
    if nfc.is_empty()
        || nfc.starts_with('/')
        || nfc.ends_with('/')
        || nfc.contains('\\')
        || nfc.chars().any(char::is_control)
    {
        return Err("invalid_rel_path");
    }
    let mut parts = Vec::new();
    for segment in nfc.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err("invalid_rel_path");
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Err("invalid_rel_path");
    }
    Ok(parts.join("/"))
}

/// Ensure a directory exists with `0o700` permissions (string-error form for legacy callers).
pub fn private_dir(path: &Path) -> std::result::Result<(), String> {
    ensure_private_dir(path).map_err(|e| {
        if e.kind() == io::ErrorKind::InvalidInput {
            "model_cache_path".into()
        } else {
            "model_cache_io".into()
        }
    })
}

/// Ensure an absolute directory exists (not a symlink) with `0o700` permissions.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be absolute without parent traversal",
        ));
    }
    fs::create_dir_all(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target path is not a regular directory",
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Non-blocking exclusive lock inside `root` (preserves legacy `embedding::lock` contract).
pub fn lock(root: &Path, name: &str) -> std::result::Result<File, String> {
    private_dir(root)?;
    let path = root.join(name);
    if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err("embedding_busy".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|_| "model_cache_io".to_string())?;
    file.try_lock().map_err(|_| "embedding_busy".to_string())?;
    Ok(file)
}

/// Acquire a cross-process advisory file lock with bounded deadline backoff.
pub fn lock_file_until(
    path: &Path,
    exclusive: bool,
    timeout: Duration,
) -> std::result::Result<File, LockError> {
    if fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(LockError::Invalid);
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(LockError::Io)?;
    let deadline = Instant::now() + timeout;
    loop {
        let result = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match result {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(LockError::Busy),
            Err(std::fs::TryLockError::Error(err)) => return Err(LockError::Io(err)),
        }
    }
}

/// Error returned by [`lock_file_until`].
#[derive(Debug)]
pub enum LockError {
    Busy,
    Invalid,
    Io(io::Error),
}

/// Atomically serialize `value` as JSON and replace `path` (legacy string-error signature).
pub fn write_json(path: &Path, value: &impl Serialize) -> std::result::Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|_| "model_cache_io".to_string())?;
    write_atomic(path, &bytes, None).map_err(|_| "model_cache_io".to_string())
}

/// Atomically serialize `value` as pretty JSON and replace `path` with optional POSIX mode.
pub fn write_json_pretty(path: &Path, value: &impl Serialize, mode: Option<u32>) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    write_atomic(path, &bytes, mode)
}

/// Write `bytes` to a sibling temp file, `fsync`, rename over `path`, and `fsync` parent dir.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    fs::create_dir_all(parent)?;
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to write through a symlink",
        ));
    }
    let mut temp = tempfile::Builder::new()
        .prefix(TEMP_FILE_PREFIX)
        .tempfile_in(parent)?;
    if let Some(perm) = mode {
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(perm))?;
    }
    temp.write_all(bytes)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    sync_dir(parent)?;
    Ok(())
}

/// Write-once atomic file creation that fails with `AlreadyExists` if `path` exists.
pub fn write_atomic_noclobber(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    fs::create_dir_all(parent)?;
    if fs::symlink_metadata(path).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination already exists",
        ));
    }
    let mut temp = tempfile::Builder::new()
        .prefix(TEMP_FILE_PREFIX)
        .tempfile_in(parent)?;
    if let Some(perm) = mode {
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(perm))?;
    }
    temp.write_all(bytes)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path).map_err(|err| err.error)?;
    sync_dir(parent)?;
    Ok(())
}

/// Flush directory metadata changes to disk.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Check whether a path is a symlink using `symlink_metadata`.
pub fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Verify no path component between `root` (exclusive) and `target` (inclusive) is a symlink.
pub fn ensure_no_symlink_components(root: &Path, target: &Path) -> io::Result<()> {
    let rel = target
        .strip_prefix(root)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "target outside root"))?;
    let mut current = root.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                if let Ok(meta) = fs::symlink_metadata(&current)
                    && meta.file_type().is_symlink()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "symlink inside vault is forbidden",
                    ));
                }
            }
            Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid path component",
                ));
            }
        }
    }
    Ok(())
}

/// Returns `true` if `meta` represents an evicted macOS FPFS iCloud Drive dataless file.
#[cfg(target_os = "macos")]
pub fn is_dataless(meta: &fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    (meta.st_flags() & SF_DATALESS) != 0
}

/// Non-macOS fallback for [`is_dataless`].
#[cfg(not(target_os = "macos"))]
pub fn is_dataless(_meta: &fs::Metadata) -> bool {
    false
}

/// Check whether `path` is either an FPFS dataless file (`SF_DATALESS`) or has a legacy
/// `.<name>.icloud` placeholder stub beside it.
pub fn is_path_evicted_in_icloud(path: &Path) -> bool {
    if let Ok(meta) = fs::symlink_metadata(path) {
        return is_dataless(&meta);
    }
    has_icloud_stub(path)
}

/// Check whether a filename is a legacy macOS iCloud placeholder stub (`.<name>.icloud`).
pub fn is_icloud_stub_name(file_name: &str) -> bool {
    file_name.starts_with('.') && file_name.ends_with(".icloud") && file_name.len() > 8
}

/// Given a logical file path (e.g. `wiki/foo.md`), check whether legacy `.foo.md.icloud` exists.
pub fn has_icloud_stub(path: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return false;
    };
    parent.join(format!(".{name}.icloud")).exists()
}

/// Returns `true` for Memivy temp files, Finder noise, and legacy iCloud stubs.
pub fn is_ignored_fs_entry(file_name: &str) -> bool {
    file_name.starts_with(TEMP_FILE_PREFIX)
        || file_name == ".DS_Store"
        || file_name == ".localized"
        || is_icloud_stub_name(file_name)
}

/// Extract file modification time in nanoseconds since UNIX_EPOCH and byte length.
pub fn stat_signature(meta: &fs::Metadata) -> (i64, i64) {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0);
    let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    (mtime_ns, size)
}
