//! User-wide Memivy local model cache shared by speech (Qwen3-ASR) and cleanup helpers.
//! Independent of app identifier, library path, and global HuggingFace caches.
use crate::fs_util::{lock, private_dir};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub type Result<T> = std::result::Result<T, String>;

/// Immutable content-addressed HuggingFace model artifact descriptor.
#[derive(Clone, Debug, Serialize)]
pub struct ModelDescriptor {
    pub repo: &'static str,
    pub revision: &'static str,
    pub file: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// Legacy embedding repo directory name eligible for optional user-triggered cleanup.
pub const OBSOLETE_EMBEDDING_REPO_DIR: &str = "models--Qwen--Qwen3-Embedding-0.6B-GGUF";

fn io(_: impl std::fmt::Display) -> String {
    "model_cache_io".into()
}

/// Resolve the user-wide Memivy model cache directory (`~/Library/Caches/com.memivy.app/models`).
pub fn model_cache_root() -> Result<PathBuf> {
    cache_root_at(&dirs::cache_dir().ok_or("model_cache_path")?)
}

pub(crate) fn cache_root_at(base: &Path) -> Result<PathBuf> {
    if !base.is_absolute() {
        return Err("model_cache_path".into());
    }
    Ok(base.join("com.memivy.app/models"))
}

/// Compute total bytes occupied by the obsolete Qwen3-Embedding cache directory, if present.
/// Never touches Qwen3-ASR speech weights.
pub fn obsolete_embedding_cache_bytes(cache_root: &Path) -> u64 {
    let dir = cache_root.join(OBSOLETE_EMBEDDING_REPO_DIR);
    dir_size_no_symlinks(&dir)
}

/// Remove only the obsolete Qwen3-Embedding cache directory, preserving Qwen3-ASR and other models.
pub fn clear_obsolete_embedding_cache(cache_root: &Path) -> Result<u64> {
    let dir = cache_root.join(OBSOLETE_EMBEDDING_REPO_DIR);
    if !dir.exists() {
        return Ok(0);
    }
    let _guard = lock(cache_root, "download.lock")?;
    let bytes = dir_size_no_symlinks(&dir);
    if dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        fs::remove_dir_all(&dir).map_err(io)?;
    }
    Ok(bytes)
}

fn dir_size_no_symlinks(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        total = total.saturating_add(dir_size_no_symlinks(&entry.path()));
    }
    total
}

/// Verify an artifact's exact byte size and SHA-256 checksum.
pub fn verify(path: &Path, descriptor: &ModelDescriptor) -> Result<()> {
    let mut file = File::open(path).map_err(io)?;
    if file.metadata().map_err(io)?.len() != descriptor.bytes {
        return Err("model_download_incomplete".into());
    }
    let mut sha = Sha256::new();
    let mut buf = [0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(io)?;
        if n == 0 {
            break;
        }
        sha.update(&buf[..n]);
    }
    if format!("{:x}", sha.finalize()) != descriptor.sha256 {
        return Err("model_cache_mismatch".into());
    }
    Ok(())
}

/// Resumable, SHA-256 verified model download helper.
pub async fn download_file(
    url: &str,
    path: &Path,
    descriptor: &ModelDescriptor,
    keep_going: impl Fn() -> bool,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        private_dir(parent)?;
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(io)?;
    let mut at = file.metadata().map_err(io)?.len();
    if at > descriptor.bytes {
        file.set_len(0).map_err(io)?;
        at = 0;
    }
    if at == descriptor.bytes {
        if verify(path, descriptor).is_ok() {
            return Ok(());
        }
        file.set_len(0).map_err(io)?;
        at = 0;
    }
    if !keep_going() {
        return Err("model_download_paused".into());
    }
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(20))
        .read_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(io)?;
    let mut response = client
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={at}-"))
        .send()
        .await
        .map_err(|_| "model_download_network".to_string())?;
    match response.status().as_u16() {
        206 => {
            let expected = format!("bytes {at}-{}/{}", descriptor.bytes - 1, descriptor.bytes);
            if response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                != Some(expected.as_str())
            {
                return Err("model_download_range".into());
            }
        }
        200 => {
            file.set_len(0).map_err(io)?;
            at = 0;
        }
        416 => return verify(path, descriptor),
        _ => return Err("model_download_network".into()),
    }
    file.seek(SeekFrom::Start(at)).map_err(io)?;
    while let Some(bytes) = response
        .chunk()
        .await
        .map_err(|_| "model_download_network".to_string())?
    {
        if !keep_going() {
            file.sync_all().map_err(io)?;
            return Err("model_download_paused".into());
        }
        if at + bytes.len() as u64 > descriptor.bytes {
            return Err("model_download_size".into());
        }
        file.write_all(&bytes).map_err(io)?;
        at += bytes.len() as u64;
    }
    file.sync_all().map_err(io)?;
    let result = verify(path, descriptor);
    if result.is_err() && at == descriptor.bytes {
        file.set_len(0).map_err(io)?;
    }
    result
}
