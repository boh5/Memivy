//! Canonical public types and errors for Memivy's LLM Wiki `VaultStore`.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

/// Display and Debug deliberately omit raw user content, API keys, and arbitrary SQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum VaultError {
    #[error("MCP is disabled; enable it in Memivy Settings and try again")]
    McpDisabled,
    #[error("Local file operation failed; check permissions and available space")]
    Io,
    #[error(
        "Permission denied accessing the Memivy folder; grant folder permission in macOS Privacy & Security or move the folder to ~/Memivy"
    )]
    PermissionDenied,
    #[error("Local index or state database error; this write was not confirmed")]
    Database,
    #[error("The library is busy; retry the original request")]
    Busy,
    #[error("Input is invalid or exceeds the allowed limit")]
    Invalid,
    #[error("Selected folder cannot be used as a Memivy library")]
    InvalidVaultPath,
    #[error("Selected folder is not empty and is not a Memivy library; choose an empty subfolder")]
    NonEmptyNonVaultDir,
    #[error("Content does not exist, was deleted, or is unavailable")]
    Unavailable,
    #[error("Content changed on disk or has an active draft; review before saving")]
    Conflict,
    #[error("This request ID was used with different content; the write was rejected")]
    RequestConflict,
    #[error("This file is currently stored in iCloud Drive and not downloaded locally")]
    CloudFileUnavailable,
    #[error("Incompatible vault or database schema version")]
    Schema,
    #[error("Data integrity check failed; no changes were committed")]
    Integrity,
    #[error("Destination already exists; choose another path")]
    DestinationExists,
    #[error("Search exceeded its local time budget; narrow your query")]
    SearchBudget,
    #[error("A collection with this name or ID already exists")]
    CollectionName,
    #[error("The collection limit has been reached; remove unused collections first")]
    NavigationLimit,
    #[error("Backup archive contains unsafe or invalid paths")]
    ZipSlip,
    #[error("This raw note is referenced by active memories; explicit confirmation is required")]
    CompiledRawRequiresConfirmation,
}

impl VaultError {
    /// Stable machine-readable error code for IPC and MCP clients.
    pub const fn code(self) -> &'static str {
        match self {
            Self::McpDisabled => "mcp_disabled",
            Self::Io => "io",
            Self::PermissionDenied => "vault_permission_denied",
            Self::Database => "database",
            Self::Busy => "busy",
            Self::Invalid => "invalid_input",
            Self::InvalidVaultPath => "invalid_vault_path",
            Self::NonEmptyNonVaultDir => "non_empty_non_vault_dir",
            Self::Unavailable => "unavailable",
            Self::Conflict => "conflict",
            Self::RequestConflict => "request_conflict",
            Self::CloudFileUnavailable => "cloud_file_unavailable",
            Self::Schema => "schema",
            Self::Integrity => "integrity",
            Self::DestinationExists => "destination_exists",
            Self::SearchBudget => "search_budget",
            Self::CollectionName => "collection_name",
            Self::NavigationLimit => "navigation_limit",
            Self::ZipSlip => "invalid_backup",
            Self::CompiledRawRequiresConfirmation => "compiled_raw_confirmation_required",
        }
    }
}

impl From<std::io::Error> for VaultError {
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::PermissionDenied {
            Self::PermissionDenied
        } else {
            Self::Io
        }
    }
}

impl From<rusqlite::Error> for VaultError {
    fn from(error: rusqlite::Error) -> Self {
        match error {
            rusqlite::Error::SqliteFailure(e, _)
                if matches!(
                    e.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                Self::Busy
            }
            rusqlite::Error::QueryReturnedNoRows => Self::Unavailable,
            rusqlite::Error::SqliteFailure(e, _)
                if e.code == rusqlite::ErrorCode::OperationInterrupted =>
            {
                Self::SearchBudget
            }
            _ => Self::Database,
        }
    }
}

impl From<crate::fs_util::LockError> for VaultError {
    fn from(error: crate::fs_util::LockError) -> Self {
        match error {
            crate::fs_util::LockError::Busy => Self::Busy,
            crate::fs_util::LockError::Invalid => Self::Invalid,
            crate::fs_util::LockError::Io(io) => Self::from(io),
        }
    }
}

pub type Result<T> = std::result::Result<T, VaultError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    Wiki,
    Raw,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecordKey {
    pub kind: RecordKind,
    pub id: String,
    pub rel_path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawOrigin {
    User,
    Voice,
    Mcp,
    Discussion,
    Imported,
}

impl RawOrigin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Voice => "voice",
            Self::Mcp => "mcp",
            Self::Discussion => "discussion",
            Self::Imported => "imported",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "user" => Some(Self::User),
            "voice" => Some(Self::Voice),
            "mcp" | "agent" => Some(Self::Mcp),
            "discussion" | "conversation" => Some(Self::Discussion),
            "imported" | "import" => Some(Self::Imported),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Authorship {
    User,
    ImportedUnknown,
    ThirdParty,
}

impl Authorship {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::ImportedUnknown => "imported_unknown",
            Self::ThirdParty => "third_party",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "user" => Some(Self::User),
            "imported_unknown" => Some(Self::ImportedUnknown),
            "third_party" => Some(Self::ThirdParty),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawCompileStatus {
    Pending,
    Compiled,
    RawOnly,
    Undone,
    CompileFailed,
}

impl RawCompileStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Compiled => "compiled",
            Self::RawOnly => "raw_only",
            Self::Undone => "undone",
            Self::CompileFailed => "compile_failed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawFrontmatter {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub created_at: String,
    pub origin: RawOrigin,
    pub source_app: String,
    pub authorship: Authorship,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Unknown YAML keys preserved verbatim for round-trip fidelity (e.g. legacy IDs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiFrontmatter {
    pub id: String,
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub collections: Vec<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub has_imported: bool,
    /// Vault-relative paths (`raw/YYYY-MM/<raw_id>.md`).
    #[serde(default)]
    pub sources: Vec<String>,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// Unknown external frontmatter keys preserved verbatim (e.g. Obsidian tags/aliases).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionMeta {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub count: usize,
    /// `"managed"`, `"folder"`, or `"frontmatter"`.
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultMeta {
    pub schema: u32,
    pub vault_id: String,
    #[serde(default)]
    pub collections: Vec<CollectionMeta>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawOverrideStatus {
    RawOnly,
    Undone,
}

impl RawOverrideStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RawOnly => "raw_only",
            Self::Undone => "undone",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "raw_only" => Some(Self::RawOnly),
            "undone" => Some(Self::Undone),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawOverrideEntry {
    pub status: RawOverrideStatus,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_op_id: Option<String>,
    pub at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawOverrides {
    pub schema: u32,
    /// Keyed by canonical vault-relative `raw/YYYY-MM/<raw_id>.md`.
    #[serde(default)]
    pub entries: BTreeMap<String, RawOverrideEntry>,
}

impl Default for RawOverrides {
    fn default() -> Self {
        Self {
            schema: 1,
            entries: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageMetaSnapshot {
    pub title: String,
    pub collections: Vec<String>,
    pub pinned: bool,
    pub summary: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOpKind {
    Create,
    Append,
    Update,
    MergeArchive,
    Trash,
    Restore,
    MetaOnly,
}

impl ChangeOpKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Append => "append",
            Self::Update => "update",
            Self::MergeArchive => "merge_archive",
            Self::Trash => "trash",
            Self::Restore => "restore",
            Self::MetaOnly => "meta_only",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "create" => Some(Self::Create),
            "append" => Some(Self::Append),
            "update" => Some(Self::Update),
            "merge_archive" => Some(Self::MergeArchive),
            "trash" => Some(Self::Trash),
            "restore" => Some(Self::Restore),
            "meta_only" => Some(Self::MetaOnly),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpActor {
    User,
    Ai,
    Mcp,
    External,
}

impl OpActor {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Ai => "ai",
            Self::Mcp => "mcp",
            Self::External => "external",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "ai" => Some(Self::Ai),
            "mcp" => Some(Self::Mcp),
            "external" => Some(Self::External),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpAction {
    Capture,
    Ingest,
    Discussion,
    Lint,
    Edit,
    Import,
    Trash,
    Restore,
    Undo,
}

impl OpAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Capture => "capture",
            Self::Ingest => "ingest",
            Self::Discussion => "discussion",
            Self::Lint => "lint",
            Self::Edit => "edit",
            Self::Import => "import",
            Self::Trash => "trash",
            Self::Restore => "restore",
            Self::Undo => "undo",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "capture" => Some(Self::Capture),
            "ingest" => Some(Self::Ingest),
            "discussion" => Some(Self::Discussion),
            "lint" => Some(Self::Lint),
            "edit" => Some(Self::Edit),
            "import" => Some(Self::Import),
            "trash" => Some(Self::Trash),
            "restore" => Some(Self::Restore),
            "undo" => Some(Self::Undo),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpStatus {
    Applied,
    Undone,
}

impl OpStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Undone => "undone",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "applied" => Some(Self::Applied),
            "undone" => Some(Self::Undone),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpReceipt {
    pub op_id: String,
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub actor: OpActor,
    pub action: OpAction,
    pub status: OpStatus,
    pub summary: String,
    pub raw_ids: Vec<String>,
    pub touched_paths: Vec<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeEntry {
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_key: Option<RecordKey>,
    pub op: ChangeOpKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_meta: Option<PageMetaSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_meta: Option<PageMetaSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_body: Option<String>,
    pub blob_pruned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoConflictReason {
    NewerEdit,
    ExternalEdit,
    DraftActive,
    Deleted,
    IcloudDataless,
    BlobPruned,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoConflict {
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_key: Option<RecordKey>,
    pub title: String,
    pub reason: UndoConflictReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<OpReceipt>,
    pub conflicts: Vec<UndoConflict>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaptureRawRequest {
    pub request_id: Option<String>,
    pub text: String,
    pub origin: RawOrigin,
    pub source_app: String,
    pub authorship: Authorship,
    pub project: Option<String>,
    pub session_uri: Option<String>,
    pub file_name: Option<String>,
    pub title: Option<String>,
    pub context: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CaptureRawResult {
    pub raw_id: String,
    pub rel_path: String,
    pub content_sha256: String,
    pub created_at: i64,
    pub duplicate: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImportFileItem {
    pub file_name: String,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImportFilesRequest {
    pub request_id: String,
    pub files: Vec<ImportFileItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportItemStatus {
    Imported,
    Duplicate,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImportedFileOutcome {
    pub file_name: String,
    pub status: ImportItemStatus,
    pub raw_id: String,
    pub rel_path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImportFilesResult {
    pub request_id: String,
    pub items: Vec<ImportedFileOutcome>,
    pub receipt: Option<OpReceipt>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WikiMutationOp {
    Create {
        slug_hint: Option<String>,
        title: String,
        summary: String,
        collections: Vec<String>,
        pinned: bool,
        sources: Vec<String>,
        body: String,
    },
    Append {
        rel_path: String,
        expected_sha256: String,
        append_markdown: String,
        new_summary: Option<String>,
        add_sources: Vec<String>,
    },
    Update {
        rel_path: String,
        expected_sha256: String,
        title: String,
        summary: String,
        collections: Vec<String>,
        pinned: bool,
        add_sources: Vec<String>,
        body: String,
    },
    MergeArchive {
        source_rel_path: String,
        source_expected_sha256: String,
        target_rel_path: String,
        target_expected_sha256: String,
        target_title: String,
        target_summary: String,
        target_collections: Vec<String>,
        target_pinned: bool,
        add_sources: Vec<String>,
        target_body: String,
    },
    UpdateMeta {
        rel_path: String,
        expected_sha256: String,
        title: Option<String>,
        summary: Option<String>,
        collections: Option<Vec<String>>,
        pinned: Option<bool>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommitOpsRequest {
    pub request_id: String,
    pub batch_id: Option<String>,
    pub turn_id: Option<String>,
    pub actor: OpActor,
    pub action: OpAction,
    pub summary: String,
    pub raw_ids: Vec<String>,
    /// Optional draft key owned by the saving editor (e.g. `wiki:<page_id>`), which is
    /// allowed and atomically consumed upon commit rather than blocking as a draft conflict.
    pub consume_draft_key: Option<String>,
    pub ops: Vec<WikiMutationOp>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedSource {
    pub raw_path: String,
    pub raw_id: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<RawOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorship: Option<Authorship>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WikiPageSummary {
    pub record_key: RecordKey,
    pub title: String,
    pub summary: String,
    pub snippet: String,
    pub collections: Vec<String>,
    pub pinned: bool,
    pub has_imported: bool,
    pub content_sha256: String,
    pub updated_at: i64,
    pub evicted_in_icloud: bool,
    pub frontmatter_error: bool,
    pub duplicate_id_conflict: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WikiPageDetail {
    pub record_key: RecordKey,
    pub title: String,
    pub summary: String,
    pub body: String,
    pub collections: Vec<String>,
    pub pinned: bool,
    pub has_imported: bool,
    pub sources: Vec<ResolvedSource>,
    pub content_sha256: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub evicted_in_icloud: bool,
    pub frontmatter_error: bool,
    pub duplicate_id_conflict: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawNoteSummary {
    pub record_key: RecordKey,
    pub raw_id: String,
    pub title: Option<String>,
    pub snippet: String,
    pub origin: RawOrigin,
    pub source_app: String,
    pub authorship: Authorship,
    pub project: Option<String>,
    pub file_name: Option<String>,
    pub status: RawCompileStatus,
    pub compiled_wiki_paths: Vec<String>,
    pub error_code: Option<String>,
    pub override_reason: Option<String>,
    pub created_at: i64,
    pub evicted_in_icloud: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawNoteDetail {
    pub record_key: RecordKey,
    pub frontmatter: RawFrontmatter,
    pub body: String,
    pub content_sha256: String,
    pub status: RawCompileStatus,
    pub compiled_wiki_paths: Vec<String>,
    pub error_code: Option<String>,
    pub override_reason: Option<String>,
    pub created_at: i64,
    pub evicted_in_icloud: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WikiListQuery {
    pub query: Option<String>,
    pub collection_id: Option<String>,
    pub pinned: bool,
    pub oldest: bool,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WikiListPage {
    pub items: Vec<WikiPageSummary>,
    pub next_offset: Option<usize>,
    pub total: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RawListQuery {
    pub status: Option<RawCompileStatus>,
    pub origin: Option<RawOrigin>,
    pub project: Option<String>,
    pub query: Option<String>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawListPage {
    pub items: Vec<RawNoteSummary>,
    pub next_offset: Option<usize>,
    pub pending_count: usize,
    pub total: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchScopeKind {
    Wiki,
    Raw,
    #[default]
    All,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FtsSearchRequest {
    pub queries: Vec<String>,
    pub scope: SearchScopeKind,
    pub collection_id: Option<String>,
    pub origin: Option<RawOrigin>,
    pub project: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub pinned: bool,
    pub limit: usize,
    pub offset: usize,
    pub excerpt_chars: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FtsSearchHit {
    pub record_key: RecordKey,
    pub title: String,
    pub snippet: String,
    pub collections: Vec<String>,
    pub has_imported: bool,
    pub compile_status: Option<RawCompileStatus>,
    pub updated_at: i64,
    pub score: f64,
    pub matched_queries: Vec<usize>,
    pub citation: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FtsSearchResult {
    pub items: Vec<FtsSearchHit>,
    pub has_more: bool,
    pub next_offset: Option<usize>,
    pub sync_stale: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelatedPage {
    pub record_key: RecordKey,
    pub title: String,
    pub summary: String,
    pub reason: String,
    pub score: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DayActivity {
    pub day: String,
    pub raw_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrashItem {
    pub trash_name: String,
    pub kind: RecordKind,
    pub original_rel_path: String,
    pub id: String,
    pub title: String,
    pub snippet: String,
    pub trashed_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangeCursor {
    pub epoch: String,
    pub sequence: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResourceChange {
    pub domain: String,
    pub entity: String,
    pub external: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LibraryChanges {
    pub cursor: ChangeCursor,
    pub reset: bool,
    pub changes: Vec<ResourceChange>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LegacyCounts {
    pub memories: usize,
    pub captures: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LegacyDbDetection {
    /// `"none"`, `"ready_to_migrate"`, or `"migrated"`.
    pub status: String,
    pub counts: Option<LegacyCounts>,
    pub obsolete_embedding_cache_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultInfo {
    pub path: String,
    pub vault_id: String,
    pub wiki_count: usize,
    pub raw_count: usize,
    pub pending_count: usize,
    pub trash_count: usize,
    pub last_lint_at: Option<i64>,
    pub auto_compile: bool,
    /// `"none"`, `"icloud"`, or `"cloud"`.
    pub synced_folder_kind: String,
    pub tcc_protected: bool,
    pub legacy_db_status: String,
    pub legacy_counts: Option<LegacyCounts>,
    pub obsolete_embedding_cache_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultSwitchMode {
    Move,
    Switch,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultBackupInfo {
    pub wiki_count: usize,
    pub raw_count: usize,
    pub total_files: usize,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultRestoreResult {
    pub restored: bool,
    pub previous_backup: PathBuf,
    pub wiki_count: usize,
    pub raw_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LegacyMigrationResult {
    pub migrated_wiki: usize,
    pub migrated_raw: usize,
    pub migrated_versions: usize,
    pub migrated_trash: usize,
    pub migrated_conversations: usize,
    pub backup_path: PathBuf,
    pub freed_embedding_cache_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncSummary {
    pub scanned_wiki: usize,
    pub scanned_raw: usize,
    pub changed_wiki: usize,
    pub changed_raw: usize,
    pub removed: usize,
    pub dataless_skipped: usize,
    pub wiki_metadata_changed: bool,
    pub changed_meta: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredDraft {
    pub key: String,
    pub payload: String,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultConversation {
    pub id: String,
    pub title: String,
    pub collection_id: Option<String>,
    pub draft: String,
    pub summary: String,
    pub summary_through_seq: i64,
    pub title_generated: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultMessageCitation {
    pub kind: RecordKind,
    pub target_id: String,
    pub cited_sha256: Option<String>,
    pub cited_rel_path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultMessage {
    pub seq: i64,
    pub id: String,
    pub turn_id: String,
    pub conversation_id: String,
    pub role: String,
    pub text: String,
    pub status: String,
    pub error_code: Option<String>,
    pub created_at: i64,
    pub citations: Vec<VaultMessageCitation>,
}
