//! Cross-process locks kept strictly on local APFS (`<app_dir>/locks/` and
//! `<app_dir>/vaults/<vault_id>/write.lock`), preserving the 4-lock MCP/updater gate
//! from `memory/access.rs` plus live `vault.json` reload support.
use super::{
    layout::{VAULT_CONFIG_FILE, VaultConfig},
    types::*,
};
use crate::fs_util::{ensure_private_dir, lock_file_until, stat_signature};
use serde::Deserialize;
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const LOCK_TIMEOUT: Duration = Duration::from_millis(750);
pub const VAULT_WRITE_LOCK_TIMEOUT: Duration = Duration::from_millis(2_000);
pub const MCP_READ_SYNC_LOCK_TIMEOUT: Duration = Duration::from_millis(150);

const ADMISSION_LOCK: &str = "mcp-admission.lock";
const REQUEST_LOCK: &str = "mcp.lock";
const UPDATE_LOCK: &str = "mcp-update.lock";
const SESSION_LOCK: &str = "mcp-sessions.lock";
const VAULT_WRITE_LOCK: &str = "write.lock";

fn locks_dir(app_dir: &Path) -> Result<PathBuf> {
    let dir = app_dir.join("locks");
    ensure_private_dir(&dir)?;
    Ok(dir)
}

/// Acquire the shared or exclusive MCP admission + request gate (always local APFS).
pub fn mcp_root_lock(app_dir: &Path, exclusive: bool) -> Result<(File, File)> {
    let dir = locks_dir(app_dir)?;
    let admission = lock_file_until(&dir.join(ADMISSION_LOCK), exclusive, LOCK_TIMEOUT)?;
    let request = lock_file_until(&dir.join(REQUEST_LOCK), exclusive, LOCK_TIMEOUT)?;
    if !exclusive {
        // Release admission once registered on the request lock so updates and exclusive
        // transitions can close new admission immediately while draining in-flight calls.
        admission.unlock()?;
    }
    Ok((admission, request))
}

/// Acquire the per-vault exclusive mutation lock (`<app_dir>/vaults/<vault_id>/write.lock`).
/// Strict lock ordering: `mcp-admission` -> `mcp` -> `write.lock` -> SQLite tx.
/// NEVER hold this lock across LLM HTTP requests.
pub fn vault_write_lock(vault_local_dir: &Path, timeout: Duration) -> Result<File> {
    ensure_private_dir(vault_local_dir)?;
    Ok(lock_file_until(
        &vault_local_dir.join(VAULT_WRITE_LOCK),
        true,
        timeout,
    )?)
}

/// Guard held by the app updater while draining MCP sessions.
#[derive(Debug)]
pub struct VaultAppUpdateGuard {
    locks_dir: PathBuf,
    _update: File,
    _requests: File,
    _admission: File,
}

impl VaultAppUpdateGuard {
    pub fn session_lock_path(&self) -> PathBuf {
        self.locks_dir.join(SESSION_LOCK)
    }

    pub fn update_lock_path(&self) -> PathBuf {
        self.locks_dir.join(UPDATE_LOCK)
    }

    pub fn wait_for_sessions(&self) -> Result<File> {
        Ok(lock_file_until(
            &self.locks_dir.join(SESSION_LOCK),
            true,
            LOCK_TIMEOUT,
        )?)
    }
}

/// Drain active MCP requests and signal running MCP sessions to close before app update.
pub fn prepare_app_update(app_dir: &Path, timeout: Duration) -> Result<VaultAppUpdateGuard> {
    let dir = locks_dir(app_dir)?;
    let deadline = Instant::now() + timeout;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let admission = lock_file_until(&dir.join(ADMISSION_LOCK), true, remaining())?;
    let requests = lock_file_until(&dir.join(REQUEST_LOCK), true, remaining())?;
    let update = lock_file_until(&dir.join(UPDATE_LOCK), true, remaining())?;
    Ok(VaultAppUpdateGuard {
        locks_dir: dir,
        _update: update,
        _requests: requests,
        _admission: admission,
    })
}

/// Session guard held by a running `memivy-mcp` process for its full lifetime.
#[derive(Debug)]
pub struct VaultMcpSession {
    _lifetime: File,
    update: File,
}

impl VaultMcpSession {
    pub fn update_requested(&self) -> Result<bool> {
        match self.update.try_lock_shared() {
            Ok(()) => {
                self.update.unlock()?;
                Ok(false)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
        }
    }
}

/// Open a new MCP session, failing immediately with `Busy` if an app update is in progress.
pub fn open_mcp_session(app_dir: &Path) -> Result<VaultMcpSession> {
    let dir = locks_dir(app_dir)?;
    let update = lock_file_until(&dir.join(UPDATE_LOCK), false, Duration::ZERO)?;
    let lifetime = lock_file_until(&dir.join(SESSION_LOCK), false, LOCK_TIMEOUT)?;
    update.unlock()?;
    Ok(VaultMcpSession {
        _lifetime: lifetime,
        update,
    })
}

/// Read `<app_dir>/mcp.json` fail-closed (missing => enabled, invalid/corrupt => disabled).
pub fn mcp_enabled(app_dir: &Path) -> bool {
    let path = app_dir.join("mcp.json");
    match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return true,
        Ok(meta) if meta.is_file() && meta.len() <= 1024 => {}
        _ => return false,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        enabled: bool,
    }
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Config>(&bytes).ok())
        .is_some_and(|cfg| cfg.enabled)
}

/// Toggle `<app_dir>/mcp.json` atomically under exclusive MCP admission+request lock.
pub fn set_mcp_enabled(app_dir: &Path, enabled: bool) -> Result<()> {
    ensure_private_dir(app_dir)?;
    let _gate = mcp_root_lock(app_dir, true)?;
    let bytes: &[u8] = if enabled {
        b"{\"enabled\":true}\n"
    } else {
        b"{\"enabled\":false}\n"
    };
    crate::fs_util::write_atomic(&app_dir.join("mcp.json"), bytes, Some(0o600))?;
    Ok(())
}

/// Tracks `<app_dir>/vault.json` stat signature so long-lived `memivy-mcp` sessions
/// detect Vault switches transparently on every tool call.
#[derive(Clone, Debug, Default)]
pub struct VaultConfigTracker {
    last_stat: Option<(i64, i64)>,
    last_path: Option<PathBuf>,
}

impl VaultConfigTracker {
    /// Returns `Some(new_path)` if `vault.json` changed since the previous check.
    pub fn check_changed(
        &mut self,
        app_dir: &Path,
        default_vault: &Path,
    ) -> Result<Option<PathBuf>> {
        let cfg_path = app_dir.join(VAULT_CONFIG_FILE);
        let current_stat = fs::symlink_metadata(&cfg_path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| stat_signature(&m));
        if current_stat == self.last_stat && self.last_path.is_some() {
            return Ok(None);
        }
        let resolved = VaultConfig::read(app_dir)?
            .map(|c| c.vault_path)
            .unwrap_or_else(|| default_vault.to_path_buf());
        self.last_stat = current_stat;
        if self.last_path.as_ref() == Some(&resolved) {
            return Ok(None);
        }
        self.last_path = Some(resolved.clone());
        Ok(Some(resolved))
    }
}
