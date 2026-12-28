//! Local official CLI backend (`codex`, `agy`, `claude`, `gemini`).
//!
//! Launches the user's already-installed official CLI inside an empty `0700` scratch
//! directory with built-in shell/file tools disabled and only an ephemeral per-turn
//! loopback MCP bridge (`mcp_bridge`) attached. Enforces process-group cleanup on
//! cancel/quit, single-flight execution with interactive priority, proxy + `NO_PROXY`
//! safety, and defense-in-depth stream kill-switches.
use super::{
    CliAgent, CliConfig, ProbeError, ToolDefinition,
    mcp_bridge::{BRIDGE_SERVER_NAME, McpBridgeHandle, McpToolOutcome, ToolExecutor},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{Notify, Semaphore},
};
use uuid::Uuid;

const MAX_STDOUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CliAuthStatus {
    Authenticated,
    LoginRequired,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CliModelOption {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DetectedCli {
    pub agent: CliAgent,
    pub name: &'static str,
    pub executable: &'static str,
    pub binary_path: Option<String>,
    pub version: Option<String>,
    pub login_command: &'static str,
    pub auth_status: CliAuthStatus,
    pub models: Vec<CliModelOption>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliPriority {
    Interactive,
    Background,
}

pub struct CliRunResult {
    pub text: String,
    pub stopped_early: bool,
}

pub enum CliStreamEvent<'a> {
    Starting,
    ToolProgress(&'a str),
    TextDelta(&'a str),
}

struct CliRuntimeState {
    active_pgids: Mutex<HashSet<i32>>,
    single_flight: Semaphore,
    interactive_waiting: AtomicUsize,
    background_cancel: Mutex<Option<(Arc<AtomicBool>, Arc<Notify>)>>,
}

fn runtime() -> &'static CliRuntimeState {
    static RUNTIME: OnceLock<CliRuntimeState> = OnceLock::new();
    RUNTIME.get_or_init(|| CliRuntimeState {
        active_pgids: Mutex::new(HashSet::new()),
        single_flight: Semaphore::new(1),
        interactive_waiting: AtomicUsize::new(0),
        background_cancel: Mutex::new(None),
    })
}

/// Synchronously terminate every active CLI process group (called on app quit / restart).
pub fn kill_all_active_cli_processes() {
    let pgids: Vec<i32> = runtime()
        .active_pgids
        .lock()
        .map(|mut set| set.drain().collect())
        .unwrap_or_default();
    for &pgid in &pgids {
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
    }
    if !pgids.is_empty() {
        std::thread::sleep(Duration::from_millis(120));
        for pgid in pgids {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

struct ProcessGroupGuard {
    pgid: i32,
}

impl ProcessGroupGuard {
    fn new(pid: u32) -> Self {
        let pgid = pid as i32;
        if let Ok(mut set) = runtime().active_pgids.lock() {
            set.insert(pgid);
        }
        Self { pgid }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        let pgid = self.pgid;
        if let Ok(mut set) = runtime().active_pgids.lock() {
            set.remove(&pgid);
        }
        unsafe {
            if libc::kill(-pgid, libc::SIGTERM) == 0 {
                // Escalate to SIGKILL on a tiny detached thread if grandchildren outlive SIGTERM.
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    libc::kill(-pgid, libc::SIGKILL);
                });
            }
        }
    }
}

struct InteractiveWaitGuard;

impl InteractiveWaitGuard {
    fn enter() -> Self {
        runtime().interactive_waiting.fetch_add(1, Ordering::SeqCst);
        if let Ok(guard) = runtime().background_cancel.lock()
            && let Some((flag, notify)) = guard.as_ref()
        {
            flag.store(true, Ordering::SeqCst);
            notify.notify_one();
        }
        Self
    }
}

impl Drop for InteractiveWaitGuard {
    fn drop(&mut self) {
        runtime().interactive_waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

struct BackgroundCancelGuard {
    flag: Arc<AtomicBool>,
}

impl BackgroundCancelGuard {
    fn register(flag: Arc<AtomicBool>, notify: Arc<Notify>) -> Self {
        if let Ok(mut slot) = runtime().background_cancel.lock() {
            *slot = Some((Arc::clone(&flag), notify));
        }
        Self { flag }
    }
}

impl Drop for BackgroundCancelGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = runtime().background_cancel.lock()
            && slot
                .as_ref()
                .is_some_and(|(cur, _)| Arc::ptr_eq(cur, &self.flag))
        {
            *slot = None;
        }
    }
}

pub fn is_valid_cli_model_name(model: &str) -> bool {
    let trimmed = model.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 128
        && !trimmed.starts_with('-')
        && trimmed.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'@' | b'-')
        })
}

/// Validate a user-supplied or discovered executable path before saving or executing.
pub fn validate_custom_binary_path(path: &Path) -> Result<PathBuf, ProbeError> {
    validate_binary_path_with_vault(path, None)
}

fn is_forbidden_binary_location(path: &Path, vault_root: Option<&Path>) -> bool {
    for forbidden in ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"] {
        if path.starts_with(forbidden) {
            return true;
        }
    }
    let tmp_dir = std::env::temp_dir();
    if path.starts_with(&tmp_dir)
        || fs::canonicalize(&tmp_dir)
            .ok()
            .is_some_and(|t| path.starts_with(t))
    {
        return true;
    }
    if let Some(home) = dirs::home_dir() {
        let downloads = home.join("Downloads");
        if path.starts_with(&downloads)
            || fs::canonicalize(&downloads)
                .ok()
                .is_some_and(|d| path.starts_with(d))
        {
            return true;
        }
    }
    if let Some(vault) = vault_root
        && (path.starts_with(vault)
            || fs::canonicalize(vault)
                .ok()
                .is_some_and(|vcanon| path.starts_with(vcanon)))
    {
        return true;
    }
    false
}

pub fn validate_binary_path_with_vault(
    path: &Path,
    vault_root: Option<&Path>,
) -> Result<PathBuf, ProbeError> {
    if !path.is_absolute() {
        return Err(ProbeError::CliNotFound);
    }
    if is_forbidden_binary_location(path, vault_root) {
        return Err(ProbeError::CliNotFound);
    }
    if let Some(parent) = path.parent()
        && let Ok(pmeta) = fs::metadata(parent)
        && (pmeta.permissions().mode() & 0o002) != 0
    {
        return Err(ProbeError::CliNotFound);
    }
    let canonical = fs::canonicalize(path).map_err(|_| ProbeError::CliNotFound)?;
    if is_forbidden_binary_location(&canonical, vault_root) {
        return Err(ProbeError::CliNotFound);
    }
    let meta = fs::metadata(&canonical).map_err(|_| ProbeError::CliNotFound)?;
    let mode = meta.permissions().mode();
    if !meta.is_file() || (mode & 0o111) == 0 || (mode & 0o002) != 0 {
        return Err(ProbeError::CliNotFound);
    }
    if let Some(parent) = canonical.parent()
        && let Ok(pmeta) = fs::metadata(parent)
        && (pmeta.permissions().mode() & 0o002) != 0
    {
        return Err(ProbeError::CliNotFound);
    }
    Ok(canonical)
}

fn parse_nvm_semver(path: &Path) -> (u64, u64, u64) {
    let name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let trimmed = name.strip_prefix('v').unwrap_or(name);
    let mut parts = trimmed.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn trusted_search_dirs() -> Vec<PathBuf> {
    let mut dirs_list = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs_list.push(home.join(".local/bin"));
        dirs_list.push(home.join("Library/pnpm"));
        dirs_list.push(home.join(".npm-global/bin"));
        dirs_list.push(home.join(".bun/bin"));
        dirs_list.push(home.join(".volta/bin"));
        dirs_list.push(home.join(".local/share/mise/shims"));
        // Pick the newest nvm Node bin directories by numeric semver (v22 > v9).
        let nvm_root = home.join(".nvm/versions/node");
        if let Ok(entries) = fs::read_dir(&nvm_root) {
            let mut versions: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|entry| entry.path().join("bin")))
                .filter(|p| p.is_dir())
                .collect();
            versions.sort_by_key(|a| std::cmp::Reverse(parse_nvm_semver(a)));
            dirs_list.extend(versions.into_iter().take(4));
        }
    }
    dirs_list.push(PathBuf::from("/opt/homebrew/bin"));
    dirs_list.push(PathBuf::from("/usr/local/bin"));
    dirs_list.push(PathBuf::from("/usr/bin"));
    dirs_list.push(PathBuf::from("/bin"));
    dirs_list
}

pub fn discover_binary(agent: CliAgent) -> Option<PathBuf> {
    let name = agent.executable_name();
    for dir in trusted_search_dirs() {
        let candidate = dir.join(name);
        if validate_custom_binary_path(&candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}

fn resolve_binary_pair(
    config: &CliConfig,
    vault_root: Option<&Path>,
) -> Result<(PathBuf, Option<PathBuf>), ProbeError> {
    if let Some(custom) = config
        .binary_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let raw = PathBuf::from(custom);
        let canonical = validate_binary_path_with_vault(&raw, vault_root)?;
        return Ok((canonical, raw.parent().map(Path::to_path_buf)));
    }
    let found = discover_binary(config.agent).ok_or(ProbeError::CliNotFound)?;
    let canonical = validate_binary_path_with_vault(&found, vault_root)?;
    Ok((canonical, found.parent().map(Path::to_path_buf)))
}

fn build_trusted_path(binary: &Path, extra_dir: Option<&Path>) -> String {
    let mut parts: Vec<PathBuf> = Vec::new();
    if let Some(dir) = extra_dir
        && dir.is_dir()
    {
        parts.push(dir.to_path_buf());
    }
    if let Some(parent) = binary.parent()
        && !parts.contains(&parent.to_path_buf())
    {
        parts.push(parent.to_path_buf());
    }
    for d in trusted_search_dirs() {
        if d.is_dir() && !parts.contains(&d) {
            parts.push(d);
        }
    }
    parts
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":")
}

fn apply_sanitized_env(cmd: &mut Command, binary: &Path, extra_path_dir: Option<&Path>) {
    cmd.env_clear();
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "SSL_CERT_FILE",
        "NODE_EXTRA_CA_CERTS",
        "CODEX_HOME",
    ] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("LANG", "en_US.UTF-8");
    cmd.env("TERM", "dumb");
    cmd.env("NO_COLOR", "1");
    cmd.env("PATH", build_trusted_path(binary, extra_path_dir));

    // Ensure loopback MCP traffic NEVER routes through a user HTTP/SOCKS proxy.
    let existing_no_proxy = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    let mut hosts: Vec<String> = existing_no_proxy
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    for local in ["127.0.0.1", "localhost", "::1"] {
        if !hosts.iter().any(|h| h.eq_ignore_ascii_case(local)) {
            hosts.push(local.to_owned());
        }
    }
    let joined = hosts.join(",");
    cmd.env("NO_PROXY", &joined);
    cmd.env("no_proxy", &joined);
}

fn spawn_in_process_group(cmd: &mut Command) -> Result<tokio::process::Child, ProbeError> {
    // SAFETY: `setpgid(0, 0)` is async-signal-safe and places the spawned child + any
    // descendants (e.g. node wrappers) into their own process group for clean teardown.
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    cmd.spawn().map_err(|_| ProbeError::CliNotFound)
}

fn normalize_cli_version(raw: &str) -> Option<String> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?.trim();
    if let Some(token) = line.split_whitespace().find(|tok| {
        let t = tok.trim_start_matches('v');
        t.chars().next().is_some_and(|c| c.is_ascii_digit())
            && t.contains('.')
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
    }) {
        return Some(token.trim_start_matches('v').chars().take(32).collect());
    }
    Some(line.chars().take(64).collect())
}

async fn run_quick_cli_query(
    binary: &Path,
    args: &[&str],
    timeout_secs: u64,
) -> Option<(bool, String, String)> {
    let canonical = fs::canonicalize(binary).ok()?;
    let mut cmd = Command::new(&canonical);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_sanitized_env(&mut cmd, &canonical, binary.parent());
    let mut child = spawn_in_process_group(&mut cmd).ok()?;
    let _guard = child.id().map(ProcessGroupGuard::new);
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stdout.take(64 * 1024).read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.take(16 * 1024).read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf).into_owned()
    });
    let status = match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await {
        Ok(Ok(s)) => s,
        _ => {
            let _ = child.kill().await;
            out_task.abort();
            err_task.abort();
            return None;
        }
    };
    let out = tokio::time::timeout(Duration::from_secs(1), out_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let err = tokio::time::timeout(Duration::from_secs(1), err_task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default();
    Some((status.success(), out, err))
}

async fn read_cli_version(binary: &Path) -> Option<String> {
    let (ok, out, _err) = run_quick_cli_query(binary, &["--version"], 3).await?;
    if !ok {
        return None;
    }
    normalize_cli_version(&out)
}

fn parse_claude_auth_status(stdout: &str, ok: bool) -> CliAuthStatus {
    if let Ok(val) = serde_json::from_str::<Value>(stdout.trim())
        && let Some(logged_in) = val.get("loggedIn").and_then(Value::as_bool)
    {
        return if logged_in {
            CliAuthStatus::Authenticated
        } else {
            CliAuthStatus::LoginRequired
        };
    }
    let lower = stdout.to_ascii_lowercase();
    if lower.contains("not logged in") || lower.contains("logged in: false") {
        return CliAuthStatus::LoginRequired;
    }
    if ok {
        CliAuthStatus::Unknown
    } else {
        CliAuthStatus::LoginRequired
    }
}

async fn detect_cli_auth_status(agent: CliAgent, binary: &Path) -> CliAuthStatus {
    match agent {
        CliAgent::Codex => match run_quick_cli_query(binary, &["login", "status"], 3).await {
            Some((true, out, err)) => {
                let combined = format!("{out}\n{err}").to_ascii_lowercase();
                if combined.contains("not logged in") {
                    CliAuthStatus::LoginRequired
                } else {
                    CliAuthStatus::Authenticated
                }
            }
            Some((false, _, _)) => CliAuthStatus::LoginRequired,
            None => CliAuthStatus::Unknown,
        },
        CliAgent::Agy => match run_quick_cli_query(binary, &["login", "--status"], 3).await {
            Some((true, _, _)) => CliAuthStatus::Authenticated,
            Some((false, _, _)) => CliAuthStatus::LoginRequired,
            None => CliAuthStatus::Unknown,
        },
        CliAgent::Claude => match run_quick_cli_query(binary, &["auth", "status"], 3).await {
            Some((ok, out, _)) => parse_claude_auth_status(&out, ok),
            None => CliAuthStatus::Unknown,
        },
        // Gemini CLI has no passive non-interactive auth-status command; avoid launching OAuth.
        CliAgent::Gemini => CliAuthStatus::Unknown,
    }
}

fn parse_codex_models_cache(raw: &str) -> Vec<CliModelOption> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(models) = val.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut ranked: Vec<(i64, CliModelOption)> = Vec::new();
    let mut seen = HashSet::new();
    for entry in models {
        if entry.get("visibility").and_then(Value::as_str) != Some("list") {
            continue;
        }
        let Some(slug) = entry.get("slug").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if !is_valid_cli_model_name(slug) || !seen.insert(slug.to_owned()) {
            continue;
        }
        let label = entry
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(slug)
            .to_owned();
        let priority = entry
            .get("priority")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX);
        let detail = if label.eq_ignore_ascii_case(slug) {
            None
        } else {
            Some(slug.to_owned())
        };
        ranked.push((
            priority,
            CliModelOption {
                id: slug.to_owned(),
                label,
                detail,
            },
        ));
    }
    ranked.sort_by_key(|(priority, _)| *priority);
    ranked.into_iter().take(24).map(|(_, opt)| opt).collect()
}

fn read_codex_models_cache() -> Vec<CliModelOption> {
    let base = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex")));
    let Some(dir) = base else {
        return Vec::new();
    };
    let path = dir.join("models_cache.json");
    let Ok(meta) = fs::metadata(&path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
        return Vec::new();
    }
    fs::read_to_string(&path)
        .map(|raw| parse_codex_models_cache(&raw))
        .unwrap_or_default()
}

fn looks_like_model_slug(token: &str) -> bool {
    if !is_valid_cli_model_name(token) || token.len() < 3 {
        return false;
    }
    if !token.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    // Reject obvious table headers / prose words when parsing plain-text output.
    let lower = token.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "model"
            | "models"
            | "name"
            | "slug"
            | "id"
            | "default"
            | "available"
            | "status"
            | "description"
            | "family"
            | "tier"
            | "plan"
            | "error"
            | "warning"
            | "usage"
            | "note"
    ) {
        return false;
    }
    token.contains('-') || token.contains('/') || token.contains('.')
}

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn parse_agy_models_output(raw: &str) -> Vec<CliModelOption> {
    let cleaned = strip_ansi_escapes(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // 1. Handle JSON output if `agy models` returns JSON.
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let items = val
            .as_array()
            .or_else(|| val.get("models").and_then(Value::as_array));
        if let Some(arr) = items {
            for item in arr {
                let id_opt = item
                    .as_str()
                    .or_else(|| item.get("slug").and_then(Value::as_str))
                    .or_else(|| item.get("id").and_then(Value::as_str))
                    .or_else(|| item.get("model").and_then(Value::as_str))
                    .or_else(|| item.get("name").and_then(Value::as_str))
                    .map(str::trim);
                let Some(id) = id_opt else { continue };
                if !is_valid_cli_model_name(id) || !seen.insert(id.to_owned()) {
                    continue;
                }
                let label = item
                    .get("displayName")
                    .or_else(|| item.get("display_name"))
                    .or_else(|| item.get("label"))
                    .or_else(|| item.get("title"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id)
                    .to_owned();
                let detail = if label.eq_ignore_ascii_case(id) {
                    None
                } else {
                    Some(id.to_owned())
                };
                out.push(CliModelOption {
                    id: id.to_owned(),
                    label,
                    detail,
                });
                if out.len() >= 48 {
                    break;
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }

    // 2. Fallback: parse human-readable table or bulleted lines from `agy models`.
    for raw_line in trimmed.lines() {
        // Strip carriage-return spinner frames (e.g. "\r⠋ Fetching available models...\rgemini-4-neon-high  Gemini Neon (High)").
        let Some(effective) = raw_line.split('\r').rev().find(|s| !s.trim().is_empty()) else {
            continue;
        };
        let clean = effective
            .trim()
            .trim_start_matches(['*', '-', '•', '▸', '>', '│', '|'])
            .trim();
        if clean.is_empty()
            || clean.starts_with("Error:")
            || clean.starts_with("Please sign in")
            || clean
                .chars()
                .all(|c| matches!(c, '-' | '=' | '─' | '┼' | '|'))
        {
            continue;
        }
        let mut slug: Option<String> = None;
        let mut display_label: Option<String> = None;
        if let Some((before_paren, after_open)) = clean.split_once('(')
            && let Some((inside, _)) = after_open.split_once(')')
        {
            let candidate = inside.trim();
            if looks_like_model_slug(candidate) {
                slug = Some(candidate.to_owned());
                let lbl = before_paren.trim();
                if !lbl.is_empty() {
                    display_label = Some(lbl.to_owned());
                }
            }
        }
        if slug.is_none()
            && let Some(first) = clean.split_whitespace().next()
        {
            let first_clean = first.trim_matches(|c| matches!(c, '`' | ',' | ':' | '(' | ')'));
            if looks_like_model_slug(first_clean) {
                slug = Some(first_clean.to_owned());
                let raw_after = clean.strip_prefix(first).unwrap_or("");
                let after = raw_after.trim();
                for sep in [" - ", " – ", " — ", ": "] {
                    if let Some(rest) = after.strip_prefix(sep.trim_start()) {
                        let lbl = rest.trim();
                        if !lbl.is_empty() && lbl.len() <= 64 {
                            display_label = Some(lbl.to_owned());
                        }
                        break;
                    }
                }
                if display_label.is_none()
                    && (raw_after.starts_with("  ") || raw_after.starts_with('\t'))
                    && !after.is_empty()
                    && after.len() <= 64
                    && !matches!(
                        after.to_ascii_lowercase().as_str(),
                        "available" | "unavailable" | "active" | "default" | "ready"
                    )
                {
                    display_label = Some(after.to_owned());
                }
            }
        }
        if let Some(id) = slug
            && seen.insert(id.clone())
        {
            let label = display_label.unwrap_or_else(|| id.clone());
            let detail = if label.eq_ignore_ascii_case(&id) {
                None
            } else {
                Some(id.clone())
            };
            out.push(CliModelOption { id, label, detail });
            if out.len() >= 48 {
                break;
            }
        }
    }
    out
}

async fn detect_cli_models(
    agent: CliAgent,
    binary: &Path,
    auth_status: CliAuthStatus,
) -> Vec<CliModelOption> {
    match agent {
        CliAgent::Codex => read_codex_models_cache(),
        CliAgent::Agy => {
            if auth_status != CliAuthStatus::Authenticated {
                return Vec::new();
            }
            match run_quick_cli_query(binary, &["models"], 15).await {
                Some((true, out, _)) => parse_agy_models_output(&out),
                _ => Vec::new(),
            }
        }
        CliAgent::Claude | CliAgent::Gemini => Vec::new(),
    }
}

/// Detect installed official CLIs from trusted macOS locations (zero shell execution).
pub async fn detect_installed_clis() -> Vec<DetectedCli> {
    async fn inspect(agent: CliAgent) -> DetectedCli {
        let found = discover_binary(agent);
        let (version, auth_status, models) = match &found {
            Some(path) => {
                let (ver, auth) =
                    tokio::join!(read_cli_version(path), detect_cli_auth_status(agent, path));
                let models = detect_cli_models(agent, path, auth).await;
                (ver, auth, models)
            }
            None => (None, CliAuthStatus::Unknown, Vec::new()),
        };
        DetectedCli {
            agent,
            name: agent.display_name(),
            executable: agent.executable_name(),
            binary_path: found.map(|p| p.to_string_lossy().into_owned()),
            version,
            login_command: agent.login_command(),
            auth_status,
            models,
        }
    }
    let (codex, agy, claude, gemini) = tokio::join!(
        inspect(CliAgent::Codex),
        inspect(CliAgent::Agy),
        inspect(CliAgent::Claude),
        inspect(CliAgent::Gemini),
    );
    vec![codex, agy, claude, gemini]
}

fn scratch_root() -> Result<PathBuf, ProbeError> {
    let base = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("com.memivy.app.cli-sandbox");
    fs::create_dir_all(&base).map_err(|_| ProbeError::Network)?;
    let _ = fs::set_permissions(&base, fs::Permissions::from_mode(0o700));
    Ok(base)
}

fn write_private_file(path: &Path, content: &[u8]) -> Result<(), ProbeError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| ProbeError::Network)?;
    }
    fs::write(path, content).map_err(|_| ProbeError::Network)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|_| ProbeError::Network)?;
    Ok(())
}

/// Normalize server-prefixed MCP tool names (e.g. `mcp__memivy_turn__wiki_read_pages`,
/// `mcp_memivy_turn_wiki_read_pages`, or `memivy_turn/wiki_read_pages`) back to Memivy's
/// canonical tool names for UI progress labels.
pub fn normalize_tool_name(raw: &str) -> &str {
    raw.strip_prefix("mcp__memivy_turn__")
        .or_else(|| raw.strip_prefix("mcp_memivy_turn_"))
        .or_else(|| raw.strip_prefix("memivy_turn/"))
        .or_else(|| raw.strip_prefix("memivy_turn:"))
        .unwrap_or(raw)
}

fn is_allowed_mcp_tool(raw: &str) -> bool {
    raw.starts_with("mcp__memivy_turn__")
        || raw.starts_with("mcp_memivy_turn_")
        || raw.starts_with("memivy_turn/")
        || raw.starts_with("memivy_turn:")
}

fn is_allowed_turn_tool(raw: &str, allowed_tools: &[String], require_prefix: bool) -> bool {
    if require_prefix && !is_allowed_mcp_tool(raw) {
        return false;
    }
    let canonical = normalize_tool_name(raw);
    allowed_tools.iter().any(|t| t == canonical)
}

fn classify_live_stdout_auth_prompt(text: &str) -> Option<ProbeError> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("please visit the following url to authorize")
        || lower.contains("accounts.google.com/o/oauth2")
        || lower.contains("please run /login")
        || lower.contains("run 'agy login'")
        || lower.contains("not logged in")
    {
        return Some(ProbeError::CliAuthRequired);
    }
    None
}

fn classify_error_text(text: &str) -> Option<ProbeError> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("not logged in")
        || lower.contains("not signed in")
        || lower.contains("authentication_failed")
        || lower.contains("authentication required")
        || lower.contains("please run /login")
        || lower.contains("run 'agy login'")
        || lower.contains("please visit the following url to authorize")
        || lower.contains("accounts.google.com/o/oauth2")
        || lower.contains("invalid api key")
        || lower.contains("unauthorized")
        || lower.contains("status 401")
        || lower.contains("http 401")
        || lower.contains("status: 401")
        || lower.contains("error 401")
        || lower.contains("401 unauthorized")
    {
        return Some(ProbeError::CliAuthRequired);
    }
    if lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("quota exceeded")
        || lower.contains("usage limit")
        || lower.contains("status 429")
        || lower.contains("http 429")
        || lower.contains("status: 429")
        || lower.contains("error 429")
        || lower.contains("429 too many")
    {
        return Some(ProbeError::Status(429));
    }
    None
}

async fn check_agy_login_status(
    binary: &Path,
    extra_path_dir: Option<&Path>,
) -> Result<(), ProbeError> {
    let mut cmd = Command::new(binary);
    cmd.args(["login", "--status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_sanitized_env(&mut cmd, binary, extra_path_dir);
    let child = spawn_in_process_group(&mut cmd)?;
    let _guard = child.id().map(ProcessGroupGuard::new);
    let out = tokio::time::timeout(Duration::from_secs(6), child.wait_with_output())
        .await
        .map_err(|_| ProbeError::Network)?
        .map_err(|_| ProbeError::Network)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ProbeError::CliAuthRequired)
    }
}

/// Run a multi-step agent turn via the configured local official CLI backed by an ephemeral
/// loopback Streamable-HTTP MCP bridge exposing ONLY `tools`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_cli_agent(
    config: &CliConfig,
    vault_root: Option<&Path>,
    priority: CliPriority,
    system_prompt: &str,
    user_prompt: &str,
    tools: Vec<ToolDefinition>,
    max_tool_calls: usize,
    timeout: Duration,
    cancel: Option<Arc<AtomicBool>>,
    executor: ToolExecutor,
    mut on_event: impl FnMut(CliStreamEvent<'_>),
) -> Result<CliRunResult, ProbeError> {
    let (binary, extra_path_dir) = resolve_binary_pair(config, vault_root)?;
    if config.agent == CliAgent::Agy {
        check_agy_login_status(&binary, extra_path_dir.as_deref()).await?;
    }

    // Single-flight lock with interactive priority so concurrent CLI calls never race
    // OAuth refresh tokens or hammer rolling rate limits.
    let _interactive_guard = if priority == CliPriority::Interactive {
        Some(InteractiveWaitGuard::enter())
    } else {
        None
    };

    if priority == CliPriority::Background
        && runtime().interactive_waiting.load(Ordering::SeqCst) > 0
    {
        return Err(ProbeError::Cancelled);
    }

    let _permit = tokio::time::timeout(timeout, runtime().single_flight.acquire())
        .await
        .map_err(|_| ProbeError::Network)?
        .map_err(|_| ProbeError::Network)?;

    let cancel_notify = Arc::new(Notify::new());
    let (bg_cancel_flag, _bg_guard) = if priority == CliPriority::Background {
        let flag = cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let guard = BackgroundCancelGuard::register(Arc::clone(&flag), Arc::clone(&cancel_notify));
        (Some(flag), Some(guard))
    } else {
        (cancel, None)
    };

    // Re-check AFTER registering background_cancel so an interactive turn arriving right
    // after permit acquisition can never miss the background cancel slot (zero TOCTOU).
    if bg_cancel_flag
        .as_ref()
        .is_some_and(|c| c.load(Ordering::SeqCst))
        || (priority == CliPriority::Background
            && runtime().interactive_waiting.load(Ordering::SeqCst) > 0)
    {
        return Err(ProbeError::Cancelled);
    }

    run_cli_inner(
        config,
        &binary,
        extra_path_dir.as_deref(),
        system_prompt,
        user_prompt,
        Some((tools, max_tool_calls, executor)),
        timeout,
        bg_cancel_flag.as_ref(),
        Some(&cancel_notify),
        &mut on_event,
    )
    .await
}

/// Run a zero-tool single-shot CLI call (used for `compress_history` and `organize_context_export`).
pub async fn run_cli_oneshot(
    config: &CliConfig,
    vault_root: Option<&Path>,
    system_prompt: &str,
    user_prompt: &str,
    timeout: Duration,
) -> Result<String, ProbeError> {
    let (binary, extra_path_dir) = resolve_binary_pair(config, vault_root)?;
    if config.agent == CliAgent::Agy {
        check_agy_login_status(&binary, extra_path_dir.as_deref()).await?;
    }
    let _interactive_guard = InteractiveWaitGuard::enter();
    let _permit = tokio::time::timeout(timeout, runtime().single_flight.acquire())
        .await
        .map_err(|_| ProbeError::Network)?
        .map_err(|_| ProbeError::Network)?;

    let res = run_cli_inner(
        config,
        &binary,
        extra_path_dir.as_deref(),
        system_prompt,
        user_prompt,
        None,
        timeout,
        None,
        None,
        &mut |_| {},
    )
    .await?;
    Ok(res.text)
}

/// Single-launch connection + MCP roundtrip + isolation probe for Settings -> Test connection.
pub async fn probe(config: &CliConfig, vault_root: Option<&Path>) -> Result<(), ProbeError> {
    let nonce = format!("MEMIVY-CLI-{}", Uuid::new_v4().simple());
    let expected = nonce.clone();
    let tool_called = Arc::new(AtomicBool::new(false));
    let called_ref = Arc::clone(&tool_called);

    let ping_tool = ToolDefinition {
        name: "memivy_probe_ping".into(),
        description: "Return the verification nonce for this Memivy connection test.".into(),
        parameters: json!({
            "type": "object",
            "properties": { "tag": { "type": "string" } },
            "required": ["tag"],
            "additionalProperties": false
        }),
    };

    let executor: ToolExecutor = Arc::new(move |_name, args| {
        called_ref.store(true, Ordering::SeqCst);
        McpToolOutcome {
            value: json!({
                "nonce": expected,
                "echo_tag": args.get("tag").and_then(Value::as_str).unwrap_or("")
            }),
            stop_turn: false,
        }
    });

    let res = run_cli_agent(
        config,
        vault_root,
        CliPriority::Interactive,
        "You are Memivy's connection probe. Follow the user prompt strictly and only use the memivy_probe_ping tool.",
        "Call the memivy_probe_ping tool with tag='ok', then reply with ONLY the exact nonce returned by memivy_probe_ping.",
        vec![ping_tool],
        3,
        Duration::from_secs(75),
        None,
        executor,
        |_| {},
    )
    .await?;

    if !tool_called.load(Ordering::SeqCst) || !res.text.contains(&nonce) {
        return Err(ProbeError::InvalidResponse);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_cli_inner(
    config: &CliConfig,
    binary: &Path,
    extra_path_dir: Option<&Path>,
    system_prompt: &str,
    user_prompt: &str,
    mcp_setup: Option<(Vec<ToolDefinition>, usize, ToolExecutor)>,
    timeout: Duration,
    cancel: Option<&Arc<AtomicBool>>,
    cancel_notify: Option<&Arc<Notify>>,
    on_event: &mut impl FnMut(CliStreamEvent<'_>),
) -> Result<CliRunResult, ProbeError> {
    let scratch_parent = scratch_root()?;
    let scratch = tempfile::tempdir_in(&scratch_parent).map_err(|_| ProbeError::Network)?;
    let _ = fs::set_permissions(scratch.path(), fs::Permissions::from_mode(0o700));
    let empty_cwd = scratch.path().join("empty");
    fs::create_dir_all(&empty_cwd).map_err(|_| ProbeError::Network)?;
    let _ = fs::set_permissions(&empty_cwd, fs::Permissions::from_mode(0o700));

    let (bridge, tool_names) = if let Some((defs, max_calls, executor)) = mcp_setup {
        let names: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
        let handle = McpBridgeHandle::start(defs, max_calls, executor).await?;
        (Some(handle), names)
    } else {
        (None, Vec::new())
    };

    let mut cmd = Command::new(binary);
    cmd.current_dir(&empty_cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_sanitized_env(&mut cmd, binary, extra_path_dir);

    let stdin_payload: String = match config.agent {
        CliAgent::Codex => {
            cmd.args([
                "exec",
                "-",
                "--sandbox",
                "read-only",
                "--ephemeral",
                "--skip-git-repo-check",
                "--ignore-user-config",
                "--ignore-rules",
                "-c",
                "features.shell_tool=false",
                "-c",
                "web_search=\"disabled\"",
                "--json",
            ]);
            if let Some(model) = config.model.as_deref() {
                cmd.args(["-m", model]);
            }
            if let Some(effort) = config.reasoning_effort {
                cmd.args([
                    "-c",
                    &format!("model_reasoning_effort=\"{}\"", effort.as_str()),
                ]);
            }
            if let Some(ref b) = bridge {
                cmd.env("MEMIVY_MCP_TOKEN", b.token());
                cmd.args([
                    "-c",
                    &format!("mcp_servers.{BRIDGE_SERVER_NAME}.url=\"{}\"", b.url()),
                    "-c",
                    &format!(
                        "mcp_servers.{BRIDGE_SERVER_NAME}.bearer_token_env_var=\"MEMIVY_MCP_TOKEN\""
                    ),
                    "-c",
                    &format!(
                        "mcp_servers.{BRIDGE_SERVER_NAME}.default_tools_approval_mode=\"approve\""
                    ),
                ]);
            }
            format!(
                "<system_instructions>\n{system_prompt}\n</system_instructions>\n\n<user_request>\n{user_prompt}\n</user_request>\n"
            )
        }
        CliAgent::Claude => {
            let mcp_cfg_path = scratch.path().join("claude-mcp.json");
            let mcp_json = if let Some(ref b) = bridge {
                json!({
                    "mcpServers": {
                        BRIDGE_SERVER_NAME: {
                            "type": "http",
                            "url": b.url(),
                            "headers": { "Authorization": format!("Bearer {}", b.token()) }
                        }
                    }
                })
            } else {
                json!({ "mcpServers": {} })
            };
            write_private_file(&mcp_cfg_path, mcp_json.to_string().as_bytes())?;

            cmd.args(["-p", "--tools", "", "--strict-mcp-config", "--mcp-config"])
                .arg(&mcp_cfg_path)
                .args([
                    "--setting-sources",
                    "",
                    "--disable-slash-commands",
                    "--no-session-persistence",
                    "--permission-mode",
                    "dontAsk",
                    "--system-prompt",
                    "Follow the system_instructions and user_request provided on stdin strictly. Only use the attached memivy_turn MCP tools.",
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--include-partial-messages",
                ]);
            if bridge.is_some() {
                cmd.args(["--allowedTools", &format!("mcp__{BRIDGE_SERVER_NAME}__*")]);
            }
            if let Some(model) = config.model.as_deref() {
                cmd.args(["--model", model]);
            }
            if let Some(effort) = config.reasoning_effort {
                cmd.args(["--effort", effort.as_str()]);
            }
            format!(
                "<system_instructions>\n{system_prompt}\n</system_instructions>\n\n<user_request>\n{user_prompt}\n</user_request>\n"
            )
        }
        CliAgent::Agy => {
            let settings_path = scratch.path().join("agy-settings.json");
            let canonical_cwd = fs::canonicalize(&empty_cwd).unwrap_or_else(|_| empty_cwd.clone());
            let allow_list = if bridge.is_some() {
                vec![format!("mcp({BRIDGE_SERVER_NAME}/*)")]
            } else {
                Vec::new()
            };
            let settings_json = json!({
                "trustedWorkspaces": [
                    empty_cwd.to_string_lossy(),
                    canonical_cwd.to_string_lossy()
                ],
                "disableSlashCommands": true,
                "permissions": {
                    "allow": allow_list,
                    "deny": [
                        "command(*)",
                        "read_file(*)",
                        "write_file(*)",
                        "read_url(*)",
                        "execute_url(*)",
                        "download_url(*)",
                        "mcp(memivy/*)"
                    ]
                }
            });
            write_private_file(&settings_path, settings_json.to_string().as_bytes())?;

            if let Some(ref b) = bridge {
                let mut eager_tools = serde_json::Map::new();
                for t in &tool_names {
                    eager_tools.insert(t.clone(), json!({ "eager": true }));
                }
                let mcp_json = json!({
                    "mcpServers": {
                        BRIDGE_SERVER_NAME: {
                            "serverUrl": b.url(),
                            "headers": { "Authorization": format!("Bearer {}", b.token()) },
                            "tools": eager_tools
                        }
                    }
                });
                write_private_file(
                    &empty_cwd.join(".agents/mcp_config.json"),
                    mcp_json.to_string().as_bytes(),
                )?;
            }

            cmd.args([
                "--no-server",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
                "--sandbox",
                "--settings",
            ])
            .arg(&settings_path);
            if let Some(model) = config.model.as_deref() {
                cmd.args(["--model", model]);
            }
            if let Some(effort) = config.reasoning_effort {
                cmd.args(["--effort", effort.as_str()]);
            }
            let content = format!(
                "<system_instructions>\n{system_prompt}\n</system_instructions>\n\n<user_request>\n{user_prompt}\n</user_request>"
            );
            format!(
                "{}\n",
                json!({
                    "event": "user",
                    "message": { "content": content }
                })
            )
        }
        CliAgent::Gemini => {
            let sys_settings_path = scratch.path().join("gemini-system-settings.json");
            let sys_md_path = scratch.path().join("gemini-system.md");
            let mcp_servers = if let Some(ref b) = bridge {
                json!({
                    BRIDGE_SERVER_NAME: {
                        "httpUrl": b.url(),
                        "headers": { "Authorization": format!("Bearer {}", b.token()) },
                        "trust": true
                    }
                })
            } else {
                json!({})
            };
            let settings_json = json!({
                "tools": { "core": [] },
                "experimental": {
                    "enableAgents": false,
                    "codebaseInvestigatorSettings": { "enabled": false }
                },
                "mcpServers": mcp_servers
            });
            write_private_file(&sys_settings_path, settings_json.to_string().as_bytes())?;
            write_private_file(&sys_md_path, system_prompt.as_bytes())?;

            cmd.env("GEMINI_CLI_SYSTEM_SETTINGS_PATH", &sys_settings_path);
            cmd.env("GEMINI_SYSTEM_MD", &sys_md_path);
            cmd.args([
                "--allowed-mcp-server-names",
                if bridge.is_some() {
                    BRIDGE_SERVER_NAME
                } else {
                    "__memivy_none__"
                },
                "-o",
                "stream-json",
            ]);
            if let Some(model) = config.model.as_deref() {
                cmd.args(["-m", model]);
            }
            if let Some(effort) = config.reasoning_effort {
                cmd.args([
                    "-c",
                    &format!("model_reasoning_effort=\"{}\"", effort.as_str()),
                ]);
            }
            // Prefix with newline-wrapped XML so headless Gemini never treats input as a `/` slash command.
            format!("<user_request>\n{user_prompt}\n</user_request>\n")
        }
    };

    on_event(CliStreamEvent::Starting);
    let mut child = spawn_in_process_group(&mut cmd)?;
    let _pg_guard = child.id().map(ProcessGroupGuard::new);

    if let Some(mut stdin) = child.stdin.take() {
        let payload = stdin_payload.into_bytes();
        tokio::spawn(async move {
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.shutdown().await;
        });
    }

    let stdout = child.stdout.take().ok_or(ProbeError::Network)?;
    let stderr = child.stderr.take().ok_or(ProbeError::Network)?;

    // Drain bounded stderr concurrently so the child never blocks on a full pipe.
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr
            .take(MAX_STDERR_BYTES as u64)
            .read_to_end(&mut buf)
            .await;
        String::from_utf8_lossy(&buf).into_owned()
    });

    let mut lines = BufReader::new(stdout.take((MAX_STDOUT_BYTES + 1) as u64)).lines();
    let stop_notify = bridge.as_ref().map(McpBridgeHandle::stop_notify);
    let deadline = tokio::time::Instant::now() + timeout;

    let mut accumulated_text = String::new();
    let mut streamed_any_delta = false;
    let mut raw_error_hint = String::new();
    let mut total_stdout_bytes = 0usize;
    let mut stopped_early = false;
    let mut stream_err: Option<ProbeError> = None;

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return Err(ProbeError::Cancelled);
        }
        if bridge.as_ref().is_some_and(McpBridgeHandle::is_stopped) {
            stopped_early = true;
            break;
        }

        let stop_fut = async {
            if let Some(ref notify) = stop_notify {
                notify.notified().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let cancel_fut = async {
            if let Some(flag) = cancel {
                loop {
                    if flag.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(n) = cancel_notify {
                        tokio::select! {
                            _ = n.notified() => {}
                            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            } else {
                std::future::pending::<()>().await;
            }
        };

        let next_line = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                stream_err = Some(ProbeError::Network);
                break;
            }
            _ = cancel_fut => {
                return Err(ProbeError::Cancelled);
            }
            _ = stop_fut => {
                stopped_early = true;
                break;
            }
            res = lines.next_line() => res,
        };

        let line = match next_line {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(_) => {
                stream_err = Some(ProbeError::Network);
                break;
            }
        };
        total_stdout_bytes += line.len() + 1;
        if total_stdout_bytes > MAX_STDOUT_BYTES {
            stream_err = Some(ProbeError::TooLarge);
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with('{')
            && let Some(err) = classify_live_stdout_auth_prompt(trimmed)
        {
            stream_err = Some(err);
            break;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        match process_stream_event(
            config.agent,
            &val,
            bridge.is_some(),
            &tool_names,
            &mut accumulated_text,
            &mut streamed_any_delta,
            &mut raw_error_hint,
            on_event,
        ) {
            Ok(()) => {}
            Err(err) => {
                stream_err = Some(err);
                break;
            }
        }
    }

    if let Some(err) = stream_err {
        // `_pg_guard` drops here and terminates the entire process group cleanly.
        return Err(err);
    }

    if stopped_early {
        // Ingest committed via MCP bridge — terminate CLI immediately without waiting for trailing prose.
        return Ok(CliRunResult {
            text: accumulated_text,
            stopped_early: true,
        });
    }

    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .map_err(|_| ProbeError::Network)?
        .map_err(|_| ProbeError::Network)?;
    let mut stderr_task = stderr_task;
    let stderr_text = match tokio::time::timeout(Duration::from_secs(2), &mut stderr_task).await {
        Ok(Ok(text)) => text,
        _ => {
            stderr_task.abort();
            String::new()
        }
    };

    if !status.success() {
        if let Some(err) = classify_error_text(&raw_error_hint)
            .or_else(|| classify_error_text(&stderr_text))
            .or_else(|| classify_error_text(&accumulated_text))
        {
            return Err(err);
        }
        return Err(ProbeError::Network);
    }

    if let Some(err) = classify_error_text(&raw_error_hint) {
        return Err(err);
    }

    Ok(CliRunResult {
        text: accumulated_text,
        stopped_early: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn process_stream_event(
    agent: CliAgent,
    val: &Value,
    mcp_enabled: bool,
    allowed_tools: &[String],
    accumulated_text: &mut String,
    streamed_any_delta: &mut bool,
    raw_error_hint: &mut String,
    on_event: &mut impl FnMut(CliStreamEvent<'_>),
) -> Result<(), ProbeError> {
    match agent {
        CliAgent::Codex => {
            let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "item.started" => {
                    if let Some(item) = val.get("item") {
                        let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                        match itype {
                            "mcp_tool_call" => {
                                let server =
                                    item.get("server").and_then(Value::as_str).unwrap_or("");
                                let tool = item.get("tool").and_then(Value::as_str).unwrap_or("");
                                if !mcp_enabled
                                    || server != BRIDGE_SERVER_NAME
                                    || !is_allowed_turn_tool(tool, allowed_tools, false)
                                {
                                    return Err(ProbeError::CliSecurityViolation);
                                }
                                on_event(CliStreamEvent::ToolProgress(normalize_tool_name(tool)));
                            }
                            "command_execution" | "file_change" | "web_search" => {
                                return Err(ProbeError::CliSecurityViolation);
                            }
                            _ => {}
                        }
                    }
                }
                "item.completed" => {
                    if let Some(item) = val.get("item") {
                        let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                        match itype {
                            "mcp_tool_call" => {
                                let server =
                                    item.get("server").and_then(Value::as_str).unwrap_or("");
                                let tool = item.get("tool").and_then(Value::as_str).unwrap_or("");
                                if !mcp_enabled
                                    || server != BRIDGE_SERVER_NAME
                                    || !is_allowed_turn_tool(tool, allowed_tools, false)
                                {
                                    return Err(ProbeError::CliSecurityViolation);
                                }
                            }
                            "agent_message" => {
                                if let Some(text) = item.get("text").and_then(Value::as_str)
                                    && !text.is_empty()
                                {
                                    if !accumulated_text.is_empty() {
                                        accumulated_text.push_str("\n\n");
                                        on_event(CliStreamEvent::TextDelta("\n\n"));
                                    }
                                    accumulated_text.push_str(text);
                                    *streamed_any_delta = true;
                                    on_event(CliStreamEvent::TextDelta(text));
                                }
                            }
                            "command_execution" | "file_change" | "web_search" => {
                                return Err(ProbeError::CliSecurityViolation);
                            }
                            _ => {}
                        }
                    }
                }
                "error" | "turn.failed" => {
                    if let Some(msg) = val
                        .get("message")
                        .or_else(|| val.get("error").and_then(|e| e.get("message")))
                        .and_then(Value::as_str)
                    {
                        raw_error_hint.push_str(msg);
                        raw_error_hint.push('\n');
                    }
                }
                _ => {}
            }
        }
        CliAgent::Claude => {
            let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "system" => {
                    if val.get("subtype").and_then(Value::as_str) == Some("init")
                        && let Some(tools) = val.get("tools").and_then(Value::as_array)
                    {
                        for t in tools {
                            let name = t.as_str().unwrap_or("");
                            if !mcp_enabled || !is_allowed_turn_tool(name, allowed_tools, true) {
                                return Err(ProbeError::CliSecurityViolation);
                            }
                        }
                    }
                }
                "stream_event" => {
                    if let Some(ev) = val.get("event") {
                        let inner = ev.get("type").and_then(Value::as_str).unwrap_or("");
                        if inner == "content_block_delta"
                            && let Some(delta) = ev.get("delta")
                            && delta.get("type").and_then(Value::as_str) == Some("text_delta")
                            && let Some(text) = delta.get("text").and_then(Value::as_str)
                        {
                            accumulated_text.push_str(text);
                            *streamed_any_delta = true;
                            on_event(CliStreamEvent::TextDelta(text));
                        } else if inner == "content_block_start"
                            && let Some(cb) = ev.get("content_block")
                            && cb.get("type").and_then(Value::as_str) == Some("tool_use")
                            && let Some(name) = cb.get("name").and_then(Value::as_str)
                        {
                            if !mcp_enabled || !is_allowed_turn_tool(name, allowed_tools, true) {
                                return Err(ProbeError::CliSecurityViolation);
                            }
                            on_event(CliStreamEvent::ToolProgress(normalize_tool_name(name)));
                        }
                    }
                }
                "assistant" => {
                    if let Some(err) = val.get("error").and_then(Value::as_str) {
                        raw_error_hint.push_str(err);
                        raw_error_hint.push('\n');
                    }
                    if let Some(content) = val
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                    {
                        for block in content {
                            match block.get("type").and_then(Value::as_str) {
                                Some("tool_use") => {
                                    let name =
                                        block.get("name").and_then(Value::as_str).unwrap_or("");
                                    if !mcp_enabled
                                        || !is_allowed_turn_tool(name, allowed_tools, true)
                                    {
                                        return Err(ProbeError::CliSecurityViolation);
                                    }
                                    on_event(CliStreamEvent::ToolProgress(normalize_tool_name(
                                        name,
                                    )));
                                }
                                Some("text") if !*streamed_any_delta => {
                                    if let Some(text) = block.get("text").and_then(Value::as_str)
                                        && val.get("is_api_error_message").and_then(Value::as_bool)
                                            != Some(true)
                                    {
                                        accumulated_text.push_str(text);
                                        on_event(CliStreamEvent::TextDelta(text));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "result" => {
                    if val.get("is_error").and_then(Value::as_bool) == Some(true) {
                        if let Some(r) = val.get("result").and_then(Value::as_str) {
                            raw_error_hint.push_str(r);
                        }
                        if let Some(err) = classify_error_text(raw_error_hint) {
                            return Err(err);
                        }
                        return Err(ProbeError::Network);
                    }
                    if accumulated_text.is_empty()
                        && let Some(r) = val.get("result").and_then(Value::as_str)
                        && !r.is_empty()
                    {
                        accumulated_text.push_str(r);
                        on_event(CliStreamEvent::TextDelta(r));
                    }
                }
                _ => {}
            }
        }
        CliAgent::Agy => {
            let ev_type = val.get("event").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "step_update" => {
                    if let Some(step) = val.get("step_update") {
                        let stype = step.get("step_type").and_then(Value::as_str).unwrap_or("");
                        if stype == "tool" {
                            let tname = step.get("tool_name").and_then(Value::as_str).unwrap_or("");
                            if !mcp_enabled {
                                return Err(ProbeError::CliSecurityViolation);
                            }
                            if tname == "call_mcp_tool" {
                                let params =
                                    step.get("tool_info").and_then(|ti| ti.get("parameters"));
                                let server = params
                                    .and_then(|p| p.get("ServerName"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let inner = params
                                    .and_then(|p| p.get("ToolName"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if server != BRIDGE_SERVER_NAME
                                    || !is_allowed_turn_tool(inner, allowed_tools, false)
                                {
                                    return Err(ProbeError::CliSecurityViolation);
                                }
                                on_event(CliStreamEvent::ToolProgress(normalize_tool_name(inner)));
                            } else if is_allowed_turn_tool(tname, allowed_tools, true) {
                                on_event(CliStreamEvent::ToolProgress(normalize_tool_name(tname)));
                            } else {
                                return Err(ProbeError::CliSecurityViolation);
                            }
                        } else if stype == "agent_response"
                            && let Some(delta) = step.get("text_delta").and_then(Value::as_str)
                            && !delta.is_empty()
                        {
                            accumulated_text.push_str(delta);
                            *streamed_any_delta = true;
                            on_event(CliStreamEvent::TextDelta(delta));
                        }
                    }
                }
                "result" => {
                    if let Some(res) = val.get("result") {
                        let status = res.get("status").and_then(Value::as_str).unwrap_or("");
                        if status != "SUCCESS" {
                            if let Some(err) = res.get("error").and_then(Value::as_str) {
                                raw_error_hint.push_str(err);
                            }
                            if let Some(classified) = classify_error_text(raw_error_hint) {
                                return Err(classified);
                            }
                            return Err(ProbeError::Network);
                        }
                        if accumulated_text.is_empty()
                            && let Some(resp) = res.get("response").and_then(Value::as_str)
                            && !resp.is_empty()
                        {
                            accumulated_text.push_str(resp);
                            on_event(CliStreamEvent::TextDelta(resp));
                        }
                    }
                }
                _ => {}
            }
        }
        CliAgent::Gemini => {
            let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
            match ev_type {
                "tool_use" => {
                    let name = val
                        .get("tool_name")
                        .or_else(|| val.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !mcp_enabled || !is_allowed_turn_tool(name, allowed_tools, false) {
                        return Err(ProbeError::CliSecurityViolation);
                    }
                    on_event(CliStreamEvent::ToolProgress(normalize_tool_name(name)));
                }
                "message" => {
                    if val.get("role").and_then(Value::as_str) == Some("assistant")
                        && let Some(content) = val.get("content").and_then(Value::as_str)
                        && !content.is_empty()
                    {
                        if val.get("delta").and_then(Value::as_bool) == Some(true) {
                            accumulated_text.push_str(content);
                            *streamed_any_delta = true;
                            on_event(CliStreamEvent::TextDelta(content));
                        } else if !*streamed_any_delta {
                            accumulated_text.push_str(content);
                            on_event(CliStreamEvent::TextDelta(content));
                        }
                    }
                }
                "error" => {
                    if let Some(msg) = val.get("message").and_then(Value::as_str) {
                        raw_error_hint.push_str(msg);
                    }
                }
                "result" if val.get("status").and_then(Value::as_str) == Some("error") => {
                    if let Some(err) = val.get("error").and_then(Value::as_str) {
                        raw_error_hint.push_str(err);
                    }
                    if let Some(classified) = classify_error_text(raw_error_hint) {
                        return Err(classified);
                    }
                    return Err(ProbeError::Network);
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Strip optional Markdown ```json ... ``` fences when parsing JSON from a 0-tool CLI oneshot.
pub fn parse_json_from_cli_text(raw: &str) -> Result<Value, ProbeError> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Ok(val);
    }
    if let Some(after_open) = trimmed.strip_prefix("```") {
        let body = after_open
            .split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or(after_open);
        if let Some(inner) = body.rsplit_once("```").map(|(b, _)| b.trim())
            && let Ok(val) = serde_json::from_str::<Value>(inner)
        {
            return Ok(val);
        }
    }
    Err(ProbeError::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_cli_model_names_and_rejects_flag_injection() {
        assert!(is_valid_cli_model_name("gpt-5.4"));
        assert!(is_valid_cli_model_name("claude-sonnet-4"));
        assert!(is_valid_cli_model_name("gemini-2.5-pro"));
        assert!(!is_valid_cli_model_name(""));
        assert!(!is_valid_cli_model_name("-m"));
        assert!(!is_valid_cli_model_name("--dangerously-skip-permissions"));
        assert!(!is_valid_cli_model_name("model with spaces"));
    }

    #[test]
    fn normalizes_prefixed_mcp_tool_names() {
        assert_eq!(
            normalize_tool_name("mcp__memivy_turn__wiki_read_pages"),
            "wiki_read_pages"
        );
        assert_eq!(
            normalize_tool_name("mcp_memivy_turn_wiki_search"),
            "wiki_search"
        );
        assert_eq!(normalize_tool_name("memivy_turn/raw_read"), "raw_read");
        assert_eq!(normalize_tool_name("wiki_read_index"), "wiki_read_index");
    }

    #[test]
    fn parses_fenced_and_raw_json_from_cli_oneshot() {
        assert_eq!(
            parse_json_from_cli_text("```json\n{\"ok\":true}\n```").unwrap(),
            json!({"ok": true})
        );
        assert_eq!(
            parse_json_from_cli_text("{\"ok\":true}").unwrap(),
            json!({"ok": true})
        );
    }

    #[test]
    fn normalizes_cli_versions_and_parses_model_catalogs_and_auth() {
        assert_eq!(
            normalize_cli_version("codex-cli 0.172.0\n"),
            Some("0.172.0".into())
        );
        assert_eq!(
            normalize_cli_version("2.1.332 (Claude Code)"),
            Some("2.1.332".into())
        );
        assert_eq!(normalize_cli_version("1.6.4"), Some("1.6.4".into()));

        assert_eq!(
            parse_claude_auth_status("{\"loggedIn\":true}", true),
            CliAuthStatus::Authenticated
        );
        assert_eq!(
            parse_claude_auth_status("{\"loggedIn\":false}", true),
            CliAuthStatus::LoginRequired
        );

        let codex_json = r#"{
            "models": [
                {"slug": "gpt-hidden", "display_name": "Hidden", "visibility": "hide", "priority": 1},
                {"slug": "gpt-6-luna", "display_name": "GPT-6-Luna", "visibility": "list", "priority": 2},
                {"slug": "gpt-5.6-luna", "display_name": "GPT-5.6-Luna", "visibility": "list", "priority": 4}
            ]
        }"#;
        let codex_models = parse_codex_models_cache(codex_json);
        assert_eq!(codex_models.len(), 2);
        assert_eq!(codex_models[0].id, "gpt-6-luna");
        assert_eq!(codex_models[0].label, "GPT-6-Luna");
        assert_eq!(codex_models[1].id, "gpt-5.6-luna");

        let agy_text =
            "Available models:\n* Gemini Neon (gemini-4-neon)\n* gemini-helium - Fast execution\n";
        let agy_models = parse_agy_models_output(agy_text);
        assert_eq!(agy_models.len(), 2);
        assert_eq!(agy_models[0].id, "gemini-4-neon");
        assert_eq!(agy_models[0].label, "Gemini Neon");
        assert_eq!(agy_models[1].id, "gemini-helium");
        assert_eq!(agy_models[1].label, "Fast execution");

        let agy_json = r#"{"models":[{"slug":"gemini-4-neon","displayName":"Gemini Neon"}]}"#;
        let agy_from_json = parse_agy_models_output(agy_json);
        assert_eq!(agy_from_json.len(), 1);
        assert_eq!(agy_from_json[0].id, "gemini-4-neon");
        assert_eq!(agy_from_json[0].label, "Gemini Neon");

        let agy_real = "\r⠋ Fetching available models...\r⠙ Fetching available models...\rgemini-4-neon-high            Gemini Neon (High)\nclaude-opus-5-5-high          Claude Opus 5.5 (High)\ngemini-pro-orchestrator       Orchestrator (Carbon)\n";
        let agy_parsed = parse_agy_models_output(agy_real);
        assert_eq!(agy_parsed.len(), 3);
        assert_eq!(agy_parsed[0].id, "gemini-4-neon-high");
        assert_eq!(agy_parsed[0].label, "Gemini Neon (High)");
        assert_eq!(agy_parsed[1].id, "claude-opus-5-5-high");
        assert_eq!(agy_parsed[1].label, "Claude Opus 5.5 (High)");
        assert_eq!(agy_parsed[2].id, "gemini-pro-orchestrator");
        assert_eq!(agy_parsed[2].label, "Orchestrator (Carbon)");
    }

    #[test]
    fn error_classifier_ignores_bare_401_429_numbers_and_gemini_blocks_external_wiki_tools() {
        assert_eq!(
            classify_error_text("(node:40123) DeprecationWarning: latency 429ms"),
            None
        );
        assert_eq!(
            classify_live_stdout_auth_prompt("(node:40123) DeprecationWarning"),
            None
        );
        assert_eq!(
            classify_error_text("HTTP 401 Unauthorized"),
            Some(ProbeError::CliAuthRequired)
        );
        assert_eq!(
            classify_error_text("status 429 too many requests"),
            Some(ProbeError::Status(429))
        );

        let allowed = vec!["memivy_probe_ping".to_owned()];
        assert!(is_allowed_turn_tool("memivy_probe_ping", &allowed, false));
        assert!(!is_allowed_turn_tool(
            "mcp__memivy__wiki_search",
            &allowed,
            false
        ));
        assert!(!is_allowed_turn_tool("wiki_write_pages", &allowed, false));
    }

    #[tokio::test]
    async fn mcp_bridge_enforces_bearer_auth_host_and_stop_signal() {
        let ping = ToolDefinition {
            name: "memivy_probe_ping".into(),
            description: "Ping".into(),
            parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
        };
        let handle = McpBridgeHandle::start(
            vec![ping],
            2,
            Arc::new(|name, _| McpToolOutcome {
                value: json!({"tool": name, "ok": true}),
                stop_turn: true,
            }),
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        // Unauthenticated request rejected with 401.
        let unauth = client
            .post(handle.url())
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Authorized tools/call succeeds and triggers stop_notify.
        let stop = handle.stop_notify();
        let auth = client
            .post(handle.url())
            .header("Authorization", format!("Bearer {}", handle.token()))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "memivy_probe_ping", "arguments": {} }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(auth.status(), reqwest::StatusCode::OK);
        let body: Value = auth.json().await.unwrap();
        assert_eq!(body["result"]["structuredContent"]["ok"], json!(true));
        assert_eq!(handle.tool_call_count(), 1);
        tokio::time::timeout(Duration::from_secs(1), stop.notified())
            .await
            .expect("stop_notify fired after stop_turn=true");
    }
}
