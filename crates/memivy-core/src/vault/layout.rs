//! Vault directory layout, path resolution, APFS-safe NFC slugs, bijective `raw_id`
//! helpers, forbidden-root validation, and Finder-copy `vault_id` collision guard.
use super::types::*;
use crate::fs_util::{
    ensure_no_symlink_components, ensure_private_dir, is_ignored_fs_entry, norm_path_key,
    normalize_nfc, normalize_rel_path, write_json_pretty,
};
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const VAULT_META_REL: &str = ".memivy/vault-meta.json";
pub const RAW_OVERRIDES_REL: &str = ".memivy/raw-overrides.json";
pub const INDEX_REL: &str = "index.md";
pub const SUB_INDEX_DIR_REL: &str = "wiki/_index";
pub const MAX_SLUG_BYTES: usize = 80;
pub const VAULT_CONFIG_FILE: &str = "vault.json";

const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Encode `len` base32 lowercase Crockford characters from random UUIDv4 bytes.
pub fn random_crockford(len: usize) -> String {
    let mut out = String::with_capacity(len);
    while out.len() < len {
        let bytes = *Uuid::new_v4().as_bytes();
        for b in bytes {
            if out.len() >= len {
                break;
            }
            out.push(CROCKFORD[(b & 0x1f) as usize] as char);
        }
    }
    out
}

/// Generate a bijective `raw_id`: `YYYY-MM-DD-HHMMSS-<6char-base32>` (pure ASCII lowercase).
pub fn generate_raw_id(dt: DateTime<Local>) -> String {
    format!("{}-{}", dt.format("%Y-%m-%d-%H%M%S"), random_crockford(6))
}

/// Generate a sortable, immutable `page_id` (`pg_<26char-crockford-base32>`).
pub fn generate_page_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let mut ts_chars = ['0'; 10];
    let mut v = ms;
    for i in (0..10).rev() {
        ts_chars[i] = CROCKFORD[(v & 0x1f) as usize] as char;
        v >>= 5;
    }
    let ts: String = ts_chars.into_iter().collect();
    format!("pg_{ts}{}", random_crockford(16))
}

/// Validate a canonical `raw_id` and compute its bijective vault-relative path
/// `raw/YYYY-MM/<raw_id>.md`.
pub fn raw_rel_path_from_id(raw_id: &str) -> Result<String> {
    if !is_valid_raw_id(raw_id) {
        return Err(VaultError::Invalid);
    }
    Ok(format!("raw/{}/{raw_id}.md", &raw_id[0..7]))
}

/// Check whether `raw_id` matches `YYYY-MM-DD-HHMMSS-<6char-base32>` (or a safe stem
/// for Finder-dropped raw files when non-strict validation is needed).
pub fn is_valid_raw_id(raw_id: &str) -> bool {
    let b = raw_id.as_bytes();
    if b.len() != 24 {
        return false;
    }
    let digit = |i: usize| b[i].is_ascii_digit();
    let dash = |i: usize| b[i] == b'-';
    digit(0)
        && digit(1)
        && digit(2)
        && digit(3)
        && dash(4)
        && digit(5)
        && digit(6)
        && dash(7)
        && digit(8)
        && digit(9)
        && dash(10)
        && digit(11)
        && digit(12)
        && digit(13)
        && digit(14)
        && digit(15)
        && digit(16)
        && dash(17)
        && b[18..24]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// Extract `raw_id` (filename stem without `.md`) from a `raw/...` vault-relative path.
pub fn raw_id_from_rel_path(rel_path: &str) -> Option<String> {
    let norm = normalize_rel_path(rel_path).ok()?;
    if !norm.starts_with("raw/") {
        return None;
    }
    let file = norm.rsplit('/').next()?;
    let stem = file
        .strip_suffix(".md")
        .or_else(|| file.strip_suffix(".txt"))
        .unwrap_or(file);
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_owned())
    }
}

/// Generate a deterministic, APFS case-insensitive & Chinese/English NFC-safe slug.
/// Enforces <= 80 UTF-8 bytes so collision suffixes and atomic temp files stay well
/// below the 255-byte APFS `NAME_MAX`.
pub fn slugify_title(title: &str) -> String {
    let nfc = normalize_nfc(title).to_lowercase();
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in nfc.chars() {
        if ch.is_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches(['-', '.']);
    let mut bounded = truncate_utf8_bytes(trimmed, MAX_SLUG_BYTES)
        .trim_matches(['-', '.'])
        .to_owned();
    if bounded.is_empty() {
        bounded = format!(
            "note-{}-{}",
            Local::now().format("%Y%m%d"),
            random_crockford(6)
        );
    }
    if is_reserved_stem(&bounded) {
        bounded = format!("page-{bounded}");
        bounded = truncate_utf8_bytes(&bounded, MAX_SLUG_BYTES)
            .trim_end_matches('-')
            .to_owned();
    }
    bounded
}

/// Generate a collection slug ID from a display name.
pub fn slugify_collection_id(name: &str) -> String {
    let nfc = normalize_nfc(name).to_lowercase();
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in nfc.chars() {
        if ch.is_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches(['-', '.']);
    let mut bounded = truncate_utf8_bytes(trimmed, 48)
        .trim_matches(['-', '.'])
        .to_owned();
    if bounded.is_empty() || bounded == "uncategorized" || is_reserved_stem(&bounded) {
        bounded = format!("col-{}", random_crockford(6));
    }
    bounded
}

fn is_reserved_stem(stem: &str) -> bool {
    matches!(
        stem,
        "index"
            | "_index"
            | "readme"
            | "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

/// Allocate a unique flat `wiki/<slug>.md` rel_path avoiding case-insensitive APFS collisions.
pub fn allocate_wiki_rel_path(
    vault_root: &Path,
    existing_norm_keys: &HashSet<String>,
    slug_base: &str,
) -> String {
    let base = slugify_title(slug_base);
    let mut candidate = format!("wiki/{base}.md");
    let mut n = 2usize;
    loop {
        let key = norm_path_key(&candidate);
        let disk = vault_root.join(&candidate);
        if !existing_norm_keys.contains(&key) && fs::symlink_metadata(&disk).is_err() {
            return candidate;
        }
        candidate = format!("wiki/{base}-{n}.md");
        n += 1;
    }
}

/// Compute a depth-aware relative POSIX Markdown link from `from_rel_path` to `to_rel_path`.
/// Example: `wiki/foo.md` -> `raw/2026-12/x.md` yields `../raw/2026-12/x.md`.
/// Example: `wiki/work/foo.md` -> `raw/2026-12/x.md` yields `../../raw/2026-12/x.md`.
/// Example: `wiki/foo.md` -> `wiki/bar.md` yields `./bar.md`.
pub fn relative_markdown_link(from_rel_path: &str, to_rel_path: &str) -> String {
    let from_parts: Vec<&str> = from_rel_path.split('/').collect();
    let to_parts: Vec<&str> = to_rel_path.split('/').collect();
    let from_dir = if from_parts.len() > 1 {
        &from_parts[..from_parts.len() - 1]
    } else {
        &[][..]
    };
    let mut common = 0;
    while common < from_dir.len()
        && common < to_parts.len().saturating_sub(1)
        && from_dir[common] == to_parts[common]
    {
        common += 1;
    }
    let up = from_dir.len() - common;
    let mut rel = Vec::new();
    if up == 0 {
        rel.push(".");
    } else {
        rel.extend(std::iter::repeat_n("..", up));
    }
    for part in &to_parts[common..] {
        rel.push(part);
    }
    rel.join("/")
}

/// Resolve a relative `.md` Markdown href from `from_rel_path` to a normalized vault-relative
/// path, returning `None` for external URLs or paths escaping the vault root.
pub fn resolve_markdown_link(from_rel_path: &str, href: &str) -> Option<String> {
    let trimmed = href.trim();
    if trimmed.is_empty()
        || trimmed.contains("://")
        || trimmed.starts_with('#')
        || trimmed.starts_with('/')
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with("javascript:")
        || trimmed.starts_with("file:")
    {
        return None;
    }
    let without_frag = trimmed.split(['#', '?']).next().unwrap_or("");
    let decoded = percent_decode_utf8(without_frag)?;
    if decoded.is_empty() || decoded.contains('\\') || decoded.chars().any(char::is_control) {
        return None;
    }
    let mut stack: Vec<String> = from_rel_path
        .split('/')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    stack.pop(); // remove current file name
    for segment in decoded.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            part => stack.push(normalize_nfc(part)),
        }
    }
    if stack.is_empty() {
        return None;
    }
    normalize_rel_path(&stack.join("/")).ok()
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Resolve a vault-relative path safely under `vault_root`, preventing traversal and symlinks.
pub fn safe_vault_join(vault_root: &Path, rel_path: &str) -> Result<PathBuf> {
    let norm = normalize_rel_path(rel_path).map_err(|_| VaultError::Invalid)?;
    let full = vault_root.join(&norm);
    ensure_no_symlink_components(vault_root, &full).map_err(|_| VaultError::Invalid)?;
    Ok(full)
}

/// Stored pointer in `<app_dir>/vault.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultConfig {
    pub vault_path: PathBuf,
}

impl VaultConfig {
    pub fn read(app_dir: &Path) -> Result<Option<Self>> {
        let path = app_dir.join(VAULT_CONFIG_FILE);
        match fs::symlink_metadata(&path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
            Ok(meta) if !meta.is_file() || meta.len() > 8192 => return Err(VaultError::Invalid),
            Ok(_) => {}
        }
        let bytes = fs::read(&path)?;
        let cfg: Self = serde_json::from_slice(&bytes).map_err(|_| VaultError::Invalid)?;
        Ok(Some(cfg))
    }

    pub fn save(&self, app_dir: &Path) -> Result<()> {
        ensure_private_dir(app_dir)?;
        write_json_pretty(&app_dir.join(VAULT_CONFIG_FILE), self, Some(0o600))?;
        Ok(())
    }
}

/// Resolve default Vault root for the current app mode.
/// Production (`!is_dev && !env_override`): `~/Memivy` (Finder-visible, zero TCC loops).
/// Dev or QA (`MEMIVY_DATA_DIR` set to a non-production app dir): `<app_dir>/vault`.
pub fn default_vault_root(app_dir: &Path, home: &Path, is_dev: bool, qa_isolated: bool) -> PathBuf {
    if is_dev || qa_isolated {
        app_dir.join("vault")
    } else {
        home.join("Memivy")
    }
}

/// Returns `true` when `MEMIVY_DATA_DIR` is explicitly set AND `app_dir` is NOT the standard
/// production `~/Library/Application Support/com.memivy.app` (case-insensitive on macOS).
pub fn is_qa_isolated_app_dir(app_dir: &Path, home: &Path) -> bool {
    is_qa_isolated_with_override(std::env::var_os("MEMIVY_DATA_DIR").is_some(), app_dir, home)
}

/// Pure helper backing [`is_qa_isolated_app_dir`] for deterministic unit testing.
pub fn is_qa_isolated_with_override(env_override: bool, app_dir: &Path, home: &Path) -> bool {
    if !env_override {
        return false;
    }
    let prod_app_dir = home.join("Library/Application Support/com.memivy.app");
    let resolved_app = resolve_absolute_path(app_dir).unwrap_or_else(|_| app_dir.to_path_buf());
    let resolved_prod = resolve_absolute_path(&prod_app_dir).unwrap_or(prod_app_dir);
    !is_same_path_case_insensitive(&resolved_app, &resolved_prod)
}

/// Classification of a user-chosen candidate Vault folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderKind {
    ExistingVault,
    EmptyDir,
}

/// Resolve an absolute path (canonicalizing its deepest existing ancestor) without `..`.
pub fn resolve_absolute_path(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(VaultError::InvalidVaultPath);
    }
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(base) => {
                let tail = path
                    .strip_prefix(ancestor)
                    .map_err(|_| VaultError::InvalidVaultPath)?;
                return Ok(base.join(tail));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Err(VaultError::InvalidVaultPath)
}

fn paths_overlap_case_insensitive(a: &Path, b: &Path) -> bool {
    let a_parts: Vec<_> = a.components().collect();
    let b_parts: Vec<_> = b.components().collect();
    let shared = a_parts.len().min(b_parts.len());
    if shared == 0 {
        return false;
    }
    a_parts[..shared]
        .iter()
        .zip(&b_parts[..shared])
        .all(|(l, r)| {
            l.as_os_str()
                .as_encoded_bytes()
                .eq_ignore_ascii_case(r.as_os_str().as_encoded_bytes())
        })
}

fn is_same_path_case_insensitive(a: &Path, b: &Path) -> bool {
    let a_parts: Vec<_> = a.components().collect();
    let b_parts: Vec<_> = b.components().collect();
    a_parts.len() == b_parts.len() && paths_overlap_case_insensitive(a, b)
}

/// Validate a candidate Vault path against system roots, `$HOME`, `Application Support`,
/// Dev-vs-Prod isolation boundaries, and non-empty non-vault directory pollution.
pub fn validate_and_classify_vault_dir(
    candidate: &Path,
    app_dir: &Path,
    home: &Path,
    is_dev: bool,
    prod_vault: Option<&Path>,
) -> Result<(PathBuf, FolderKind)> {
    let resolved = resolve_absolute_path(candidate)?;
    let home_resolved = resolve_absolute_path(home)?;
    let app_support = home_resolved.join("Library/Application Support");
    let prod_app_dir = app_support.join("com.memivy.app");

    // Reject root and system top-level directories.
    let forbidden_exact: Vec<PathBuf> = vec![
        PathBuf::from("/"),
        PathBuf::from("/System"),
        PathBuf::from("/Applications"),
        PathBuf::from("/Library"),
        PathBuf::from("/Users"),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        home_resolved.clone(),
        home_resolved.join("Library"),
        home_resolved.join("Desktop"),
        home_resolved.join("Documents"),
        home_resolved.join("Downloads"),
        app_support.clone(),
    ];
    for forbidden in &forbidden_exact {
        if is_same_path_case_insensitive(&resolved, forbidden) {
            return Err(VaultError::InvalidVaultPath);
        }
    }
    // Reject anything inside /System or /Applications.
    for prefix in [Path::new("/System"), Path::new("/Applications")] {
        if resolved.starts_with(prefix) {
            return Err(VaultError::InvalidVaultPath);
        }
    }
    // Never allow opening production app_dir or production vault from Memivy Dev.
    if is_dev {
        if paths_overlap_case_insensitive(&resolved, &prod_app_dir) {
            return Err(VaultError::InvalidVaultPath);
        }
        if let Some(prod_v) = prod_vault
            && let Ok(prod_v_res) = resolve_absolute_path(prod_v)
            && paths_overlap_case_insensitive(&resolved, &prod_v_res)
        {
            return Err(VaultError::InvalidVaultPath);
        }
        // Reject production default ~/Memivy in dev mode too.
        let default_prod = home_resolved.join("Memivy");
        if paths_overlap_case_insensitive(&resolved, &default_prod) {
            return Err(VaultError::InvalidVaultPath);
        }
    }
    // Reject arbitrary folders directly inside ~/Library/Application Support unless it is
    // strictly inside this process's own `app_dir` (e.g. `<app_dir>/vault` for Dev/QA).
    let app_dir_resolved = resolve_absolute_path(app_dir)?;
    if resolved.starts_with(&app_support) && !resolved.starts_with(&app_dir_resolved) {
        return Err(VaultError::InvalidVaultPath);
    }
    // Reject putting Vault at exact app_dir root (would collide with models.json & locks/).
    if is_same_path_case_insensitive(&resolved, &app_dir_resolved) {
        return Err(VaultError::InvalidVaultPath);
    }

    if let Ok(meta) = fs::symlink_metadata(&resolved) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(VaultError::InvalidVaultPath);
        }
        if resolved.join(VAULT_META_REL).is_file()
            || (resolved.join("wiki").is_dir() && resolved.join("raw").is_dir())
        {
            return Ok((resolved, FolderKind::ExistingVault));
        }
        let mut has_real_entries = false;
        for entry in fs::read_dir(&resolved)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(s) = name.to_str()
                && is_ignored_fs_entry(s)
            {
                continue;
            }
            has_real_entries = true;
            break;
        }
        if has_real_entries {
            return Err(VaultError::NonEmptyNonVaultDir);
        }
        Ok((resolved, FolderKind::EmptyDir))
    } else {
        Ok((resolved, FolderKind::EmptyDir))
    }
}

/// Enforce Dev-vs-Prod isolation whenever `is_dev == true`: Memivy Dev may never open
/// production `~/Library/Application Support/com.memivy.app`, default `~/Memivy`, or the
/// production vault recorded in production `vault.json`.
pub fn ensure_dev_not_touching_prod(candidate: &Path, home: &Path) -> Result<()> {
    let resolved = resolve_absolute_path(candidate)?;
    let home_resolved = resolve_absolute_path(home)?;
    let prod_app_dir = home_resolved.join("Library/Application Support/com.memivy.app");
    if paths_overlap_case_insensitive(&resolved, &prod_app_dir) {
        return Err(VaultError::InvalidVaultPath);
    }
    let default_prod = home_resolved.join("Memivy");
    if paths_overlap_case_insensitive(&resolved, &default_prod) {
        return Err(VaultError::InvalidVaultPath);
    }
    if let Ok(Some(prod_cfg)) = VaultConfig::read(&prod_app_dir)
        && let Ok(prod_vault) = resolve_absolute_path(&prod_cfg.vault_path)
        && paths_overlap_case_insensitive(&resolved, &prod_vault)
    {
        return Err(VaultError::InvalidVaultPath);
    }
    Ok(())
}

/// Returns `true` if `dir` does not exist, is completely empty (ignoring Finder noise), or is
/// a freshly-initialized empty Memivy Vault (0 user files in `wiki/`, `raw/`, `.trash/`).
pub fn is_empty_or_fresh_empty_vault(dir: &Path) -> Result<bool> {
    if !dir.exists() {
        return Ok(true);
    }
    if !dir.is_dir() || dir.is_symlink() {
        return Ok(false);
    }
    let mut only_vault_skeleton = true;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            return Ok(false);
        };
        if is_ignored_fs_entry(name) {
            continue;
        }
        match name {
            "raw" | "wiki" | ".trash" => {
                if dir_has_any_user_files(&entry.path(), name == "wiki")? {
                    return Ok(false);
                }
            }
            ".memivy" | INDEX_REL => {}
            _ => {
                only_vault_skeleton = false;
                break;
            }
        }
    }
    Ok(only_vault_skeleton)
}

fn dir_has_any_user_files(dir: &Path, skip_sub_index: bool) -> Result<bool> {
    if !dir.is_dir() || dir.is_symlink() {
        return Ok(false);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in fs::read_dir(&cur)? {
            let entry = entry?;
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                return Ok(true);
            };
            if is_ignored_fs_entry(name) {
                continue;
            }
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                if skip_sub_index && name == "_index" && cur == dir {
                    continue;
                }
                stack.push(path);
            } else {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Detect whether `vault_root` resides inside iCloud Drive, another cloud sync folder,
/// or a macOS TCC-protected location (`Desktop`, `Documents`, `Downloads`, `iCloud Drive`).
pub fn detect_folder_environment(vault_root: &Path, home: &Path) -> (&'static str, bool) {
    let s = vault_root.to_string_lossy();
    let is_icloud = s.contains("/Library/Mobile Documents/")
        || s.contains("/Library/Mobile Documents")
        || s.contains("/iCloud Drive/");
    let is_other_cloud = s.contains("/Library/CloudStorage/")
        || s.contains("/Dropbox/")
        || s.contains("/OneDrive")
        || s.contains("/Google Drive");
    let synced_kind = if is_icloud {
        "icloud"
    } else if is_other_cloud {
        "cloud"
    } else {
        "none"
    };
    let tcc_protected = is_icloud
        || vault_root.starts_with(home.join("Desktop"))
        || vault_root.starts_with(home.join("Documents"))
        || vault_root.starts_with(home.join("Downloads"));
    (synced_kind, tcc_protected)
}

/// Ensure required Vault directories (`raw/`, `wiki/`, `.trash/`, `.memivy/`) exist.
pub fn ensure_vault_dirs(vault_root: &Path) -> Result<()> {
    for sub in ["raw", "wiki", ".trash", ".memivy"] {
        let dir = vault_root.join(sub);
        if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(VaultError::InvalidVaultPath);
        }
        fs::create_dir_all(&dir)?;
    }
    Ok(())
}

/// Read `.memivy/vault-meta.json` if valid, or initialize it with a new `vault_id`.
/// Applies the Finder-copy `vault_id` collision guard using `read_last_path_fn`.
pub fn load_or_init_vault_meta<F>(
    vault_root: &Path,
    read_last_canonical_path: F,
) -> Result<(VaultMeta, bool /* forked */)>
where
    F: Fn(&str) -> Option<PathBuf>,
{
    ensure_vault_dirs(vault_root)?;
    let canonical_root = fs::canonicalize(vault_root)?;
    let meta_path = canonical_root.join(VAULT_META_REL);
    let mut forked = false;
    let mut meta = match fs::symlink_metadata(&meta_path) {
        Ok(m) if m.is_file() && m.len() <= 512 * 1024 => {
            let bytes = fs::read(&meta_path)?;
            let parsed: VaultMeta =
                serde_json::from_slice(&bytes).map_err(|_| VaultError::Integrity)?;
            if parsed.schema != 1 || parsed.vault_id.trim().is_empty() {
                return Err(VaultError::Schema);
            }
            parsed
        }
        Ok(_) => return Err(VaultError::Integrity),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let fresh = VaultMeta {
                schema: 1,
                vault_id: Uuid::new_v4().to_string(),
                collections: Vec::new(),
            };
            write_json_pretty(&meta_path, &fresh, None)?;
            return Ok((fresh, false));
        }
        Err(err) => return Err(err.into()),
    };

    // Finder-copy vault_id collision guard:
    // If another live directory STILL owns this vault_id, fork a new vault_id for this copy.
    if let Some(prev_path) = read_last_canonical_path(&meta.vault_id)
        && prev_path != canonical_root
    {
        let prev_meta_path = prev_path.join(VAULT_META_REL);
        let prev_still_owns_id = fs::read(&prev_meta_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<VaultMeta>(&b).ok())
            .is_some_and(|other| other.vault_id == meta.vault_id);
        if prev_still_owns_id {
            meta.vault_id = Uuid::new_v4().to_string();
            write_json_pretty(&meta_path, &meta, None)?;
            forked = true;
        }
    }

    Ok((meta, forked))
}

/// Read `.memivy/raw-overrides.json`, defaulting to empty if absent.
pub fn load_raw_overrides(vault_root: &Path) -> Result<RawOverrides> {
    let path = vault_root.join(RAW_OVERRIDES_REL);
    match fs::symlink_metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(RawOverrides::default()),
        Err(err) => Err(err.into()),
        Ok(m) if !m.is_file() || m.len() > 2 * 1024 * 1024 => Err(VaultError::Integrity),
        Ok(_) => {
            let bytes = fs::read(&path)?;
            serde_json::from_slice(&bytes).map_err(|_| VaultError::Integrity)
        }
    }
}

/// Serialize `.memivy/raw-overrides.json` deterministically.
pub fn serialize_raw_overrides(overrides: &RawOverrides) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(overrides).map_err(|_| VaultError::Invalid)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Serialize `.memivy/vault-meta.json` deterministically.
pub fn serialize_vault_meta(meta: &VaultMeta) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(meta).map_err(|_| VaultError::Invalid)?;
    bytes.push(b'\n');
    Ok(bytes)
}
