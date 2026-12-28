use crate::errors::HostError;
use memivy_core::{
    fs_util::normalize_rel_path,
    model::LlmBackend,
    vault::{
        Authorship, CaptureRawRequest, ChangeCursor, ChangeEntry, ChangeOpKind, CommitOpsRequest,
        FtsSearchRequest, OpAction, OpActor, OpReceipt, OpStatus, PageMetaSnapshot,
        RawCompileStatus, RawListQuery, RawNoteDetail, RawOrigin, RawOverrideStatus, RecordKey,
        RecordKind, SearchScopeKind, TrashItem, UndoConflict, UndoConflictReason, VaultConfig,
        VaultError, VaultInfo, VaultStore, VaultSwitchMode, VaultWatcher, WikiListQuery,
        WikiMutationOp, WikiPageDetail, frontmatter, layout, locks, migrate_legacy_db,
        state_db::now_ms,
    },
    wiki_agent::{self, DiscussionOptions, IngestCoalescer, LintFinding, TurnExecution},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tauri::{Emitter, Manager};

pub(crate) type HostResult<T> = std::result::Result<T, HostError>;

pub(crate) struct Workspace {
    pub(crate) app_dir: PathBuf,
    pub(crate) is_dev: bool,
    store: RwLock<VaultStore>,
    watcher: Mutex<Option<VaultWatcher>>,
    pub(crate) ingest_coalescer: IngestCoalescer,
    compiling_raws: Arc<Mutex<HashSet<String>>>,
    queued_raws: Arc<Mutex<HashSet<String>>>,
    raw_compile_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    pub(crate) config: PathBuf,
    pub(crate) restore_request: Mutex<Option<crate::backup::RestartRequest>>,
    pub(crate) prepared_backups: Mutex<HashMap<String, crate::backup::StagedBackup>>,
    pub(crate) import_request: Mutex<Option<crate::imports::PendingImport>>,
    pub(crate) exiting: AtomicBool,
    tasks: Mutex<HashMap<String, (String, tokio::task::AbortHandle)>>,
}

impl Workspace {
    pub(crate) fn store(&self) -> VaultStore {
        self.store.read().unwrap().clone()
    }

    pub(crate) fn pause_watcher(&self) {
        self.watcher.lock().unwrap().take();
    }

    pub(crate) fn restart_watcher(&self, app: &tauri::AppHandle) {
        let store = self.store();
        let watcher = start_vault_watcher(app.clone(), store);
        *self.watcher.lock().unwrap() = watcher;
    }

    pub(crate) fn swap_store(&self, app: &tauri::AppHandle, new_store: VaultStore) {
        self.pause_watcher();
        *self.store.write().unwrap() = new_store.clone();
        self.queued_raws.lock().unwrap().clear();
        self.compiling_raws.lock().unwrap().clear();
        emit_vault_reset_changes(&new_store);
        let watcher = start_vault_watcher(app.clone(), new_store);
        *self.watcher.lock().unwrap() = watcher;
    }

    fn has_active_work(&self, app: &tauri::AppHandle) -> bool {
        if self.tasks.lock().is_ok_and(|t| !t.is_empty()) {
            return true;
        }
        if self.restore_request.lock().is_ok_and(|r| r.is_some()) {
            return true;
        }
        if self.import_request.lock().is_ok_and(|i| i.is_some()) {
            return true;
        }
        if self.compiling_raws.lock().is_ok_and(|c| !c.is_empty()) {
            return true;
        }
        if app.state::<crate::voice::Voice>().0.active() {
            return true;
        }
        false
    }

    fn enqueue_auto_ingest_pending(&self, app: &tauri::AppHandle) {
        if self.exiting.load(Ordering::Relaxed) || crate::updates::preparing() {
            return;
        }
        let store = self.store();
        if !store.state_db().auto_compile().unwrap_or(true) {
            return;
        }
        if !model_available(self) {
            return;
        }
        let Ok(page) = store.list_raw(&RawListQuery {
            status: Some(RawCompileStatus::Pending),
            limit: 20,
            ..Default::default()
        }) else {
            return;
        };
        let compiling = self.compiling_raws.lock().unwrap();
        let mut queued = self.queued_raws.lock().unwrap();
        for item in page.items {
            // Imported files NEVER auto-compile; they wait for explicit user action.
            if item.origin == RawOrigin::Imported
                || item.authorship != Authorship::User
                || item.evicted_in_icloud
            {
                continue;
            }
            if !compiling.contains(&item.raw_id) && queued.insert(item.raw_id.clone()) {
                let _ = self.ingest_coalescer.enqueue(item.raw_id);
            }
        }
        let _ = app;
    }
}

// =============================================================================
// UI-Facing IPC Projection Types (Exact Contract from #22 + #30)
// =============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UiRecordKey {
    pub(crate) kind: String,
    pub(crate) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rel_path: Option<String>,
}

impl UiRecordKey {
    pub(crate) fn memory(id: String, rel_path: Option<String>) -> Self {
        Self {
            kind: "memory".into(),
            id,
            rel_path,
        }
    }

    pub(crate) fn raw(id: String, rel_path: Option<String>) -> Self {
        Self {
            kind: "raw".into(),
            id,
            rel_path,
        }
    }

    pub(crate) fn from_core(key: RecordKey) -> Self {
        match key.kind {
            RecordKind::Wiki => Self::memory(key.id, Some(key.rel_path)),
            RecordKind::Raw => Self::raw(key.id, Some(key.rel_path)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UiSource {
    pub(crate) kind: String,
    pub(crate) id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rel_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UiOrigin {
    pub(crate) kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) message_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) confirmed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) authorship: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiTopic {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) collection_id: Option<String>,
}

impl From<memivy_core::vault::VaultConversation> for UiTopic {
    fn from(c: memivy_core::vault::VaultConversation) -> Self {
        Self {
            id: c.id,
            title: c.title,
            updated_at: c.updated_at,
            collection_id: c.collection_id,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiRow {
    key: UiRecordKey,
    title: String,
    snippet: String,
    updated_at: i64,
    origin: Option<UiOrigin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_kind: Option<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
struct UiPage {
    items: Vec<UiRow>,
    next_offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    degraded_reason: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct UiLibraryQuery {
    query: String,
    trash: bool,
    origin: Option<String>,
    project: Option<String>,
    since: Option<i64>,
    until: Option<i64>,
    offset: Option<usize>,
    limit: Option<usize>,
    pinned: Option<bool>,
    collection_id: Option<String>,
    exclude_collection_id: Option<String>,
    oldest: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
struct UiVersion {
    id: String,
    memory_id: String,
    parent_id: Option<String>,
    title: String,
    body: String,
    actor: String,
    reason: String,
    created_at: i64,
    capture_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
struct UiRaw {
    id: String,
    text: String,
    origin: UiOrigin,
    created_at: i64,
}

#[derive(Clone, Debug, Serialize)]
struct UiDetailSource {
    id: String,
    capture: Option<UiRaw>,
    conversation_available: Option<bool>,
}

#[derive(Clone, Debug, Serialize)]
struct UiDetail {
    key: UiRecordKey,
    state: String,
    title: String,
    body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_sha256: Option<String>,
    evicted_in_icloud: bool,
    external_modified: bool,
    current: UiVersion,
    history: Vec<UiVersion>,
    history_count: usize,
    source_count: usize,
    sources: Vec<UiDetailSource>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct UiReceipt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) op_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) batch_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    pub(crate) status: String,
    pub(crate) request_id: String,
    pub(crate) capture_id: Option<String>,
    pub(crate) before_version: Option<String>,
    pub(crate) memory_id: Option<String>,
    pub(crate) after_version: Option<String>,
    pub(crate) action: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) raw_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) touched_paths: Vec<String>,
    pub(crate) created_at: i64,
}

#[derive(Clone, Debug, Serialize)]
struct UiMemoryReceipt {
    #[serde(flatten)]
    receipt: UiReceipt,
    logical_input_id: Option<String>,
    record_after_version: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct UiChangeEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_key: Option<UiRecordKey>,
    op: ChangeOpKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    before_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    before_meta: Option<PageMetaSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_meta: Option<PageMetaSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    before_body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_body: Option<String>,
    blob_pruned: bool,
}

#[derive(Clone, Debug, Serialize)]
struct UiUndoConflict {
    #[serde(skip_serializing_if = "Option::is_none")]
    rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_key: Option<UiRecordKey>,
    title: String,
    reason: UndoConflictReason,
}

#[derive(Clone, Debug, Serialize)]
struct UiAgentUndoResult {
    receipt: Option<UiReceipt>,
    conflicts: Vec<UiUndoConflict>,
}

#[derive(Clone, Debug, Serialize)]
struct UiAgentChangeGroup {
    input_id: String,
    receipts: Vec<UiReceipt>,
}

#[derive(Clone, Debug, Serialize)]
struct UiLintApplyResult {
    receipt: Option<UiReceipt>,
    conflicts: Vec<UiUndoConflict>,
}

#[derive(Clone, Debug, Serialize)]
struct UiVaultMigrateResult {
    migrated_wiki: usize,
    migrated_raw: usize,
    skipped: usize,
    backup_path: String,
    freed_embedding_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
struct UiCompiledPageRef {
    id: String,
    rel_path: String,
    title: String,
}

#[derive(Clone, Debug, Serialize)]
struct UiRawItem {
    id: String,
    rel_path: String,
    text: String,
    snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<String>,
    origin: UiOrigin,
    created_at: i64,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<String>,
    compiled_pages: Vec<UiCompiledPageRef>,
}

#[derive(Clone, Debug, Serialize)]
struct UiRawPage {
    items: Vec<UiRawItem>,
    next_offset: Option<usize>,
    pending_count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct UiRawCompileResult {
    topic: Option<UiTopic>,
    receipt: Option<UiReceipt>,
    compiled_count: usize,
    remaining_pending: usize,
}

#[derive(Clone, Debug, Serialize)]
struct UiCollection {
    id: String,
    name: String,
    description: String,
    revision: i64,
    count: usize,
    source: String,
}

#[derive(Clone, Debug, Serialize)]
struct UiRecordNavigation {
    pinned: bool,
    collections: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
struct UiRelated {
    memory_id: String,
    version_id: String,
    title: String,
    snippet: String,
    source: UiSource,
}

#[derive(Clone, Debug, Serialize)]
struct UiActivityDay {
    date: String,
    count: usize,
}

#[derive(Clone, Debug, Serialize)]
struct UiActivitySummary {
    memory_count: usize,
    days: Vec<UiActivityDay>,
}

#[derive(Clone, Debug, Serialize)]
struct UiActivityRow {
    #[serde(flatten)]
    row: UiRow,
    id: String,
}

#[derive(Clone, Debug, Serialize)]
struct UiActivityRecords {
    items: Vec<UiActivityRow>,
    next_offset: Option<usize>,
}

#[derive(Clone, Debug, Serialize)]
struct UiMessageCitation {
    source: UiSource,
    available: bool,
}

#[derive(Clone, Debug, Serialize)]
struct UiMessage {
    seq: i64,
    id: String,
    text: String,
    role: String,
    turn_id: String,
    status: String,
    error_code: Option<String>,
    progress: Option<String>,
    followups: Vec<String>,
    receipts: Vec<UiReceipt>,
    citations: Vec<UiMessageCitation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lint_findings: Vec<LintFinding>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    lint_has_more: bool,
}

#[derive(Clone, Debug, Serialize)]
struct UiSourceEvidence {
    source: UiSource,
    title: String,
    text: String,
    truncated: bool,
    recorded_at: i64,
    current: bool,
    edited_since_cited: bool,
    start: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UiDraft {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context_export: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) destination: Option<UiDestination>,
    pub(crate) key: String,
    pub(crate) request_id: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) expected_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<Vec<UiSource>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<UiOrigin>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum UiDestination {
    New,
    Existing {
        memory_id: String,
        expected_version: String,
    },
}

#[derive(Clone, Debug, Serialize)]
struct UiDependency {
    domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    entity: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct UiLibraryChanges {
    cursor: ChangeCursor,
    reset: bool,
    changes: Vec<UiDependency>,
}

// =============================================================================
// Helpers & Conversions
// =============================================================================

pub(crate) fn model_available(state: &Workspace) -> bool {
    validate_config(&state.config).is_ok() && crate::models::read_llm(state).is_ok()
}

pub(crate) fn read_model(state: &Workspace) -> HostResult<LlmBackend> {
    validate_config(&state.config)?;
    crate::models::read_llm(state).map_err(|_| HostError::new("model_required"))
}

fn validate_config(path: &std::path::Path) -> HostResult<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    crate::storage::validate_config_path(path, home.as_deref()).map_err(HostError::from)
}

fn require(window: &tauri::WebviewWindow) -> HostResult<()> {
    if matches!(window.label(), "main" | "capture") {
        Ok(())
    } else {
        Err(HostError::new("forbidden"))
    }
}

pub(crate) fn require_main(window: &tauri::WebviewWindow) -> HostResult<()> {
    if window.label() == "main" {
        Ok(())
    } else {
        Err(HostError::new("main_window_required"))
    }
}

pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> memivy_core::vault::Result<T> + Send + 'static,
) -> HostResult<T> {
    crate::updates::spawn_blocking(work)
        .await
        .map_err(|_| HostError::new("operation_failed"))?
        .map_err(HostError::from)
}

pub(crate) fn load_topic(store: &VaultStore, id: &str) -> memivy_core::vault::Result<UiTopic> {
    store
        .state_db()
        .list_conversations(500)?
        .into_iter()
        .find(|conv| conv.id == id)
        .map(UiTopic::from)
        .ok_or(VaultError::Unavailable)
}

pub(crate) fn read_draft_body_empty(
    store: &VaultStore,
    key: &str,
) -> memivy_core::vault::Result<bool> {
    let Some(stored) = store.state_db().read_draft(key)? else {
        return Ok(true);
    };
    let parsed: Option<UiDraft> = serde_json::from_str(&stored.payload).ok();
    Ok(parsed.is_none_or(|d| d.body.is_empty()))
}

fn raw_origin_to_ui(
    origin: RawOrigin,
    source_app: &str,
    authorship: Authorship,
    project: Option<&str>,
    uri: Option<&str>,
    file_name: Option<&str>,
) -> UiOrigin {
    let (conversation_id, message_id) = uri
        .and_then(|u| u.strip_prefix("memivy://discussion/"))
        .map(|rest| match rest.split_once('#') {
            Some((cid, mid)) => (Some(cid.to_owned()), Some(mid.to_owned())),
            None => (Some(rest.to_owned()), None),
        })
        .unwrap_or((None, None));
    UiOrigin {
        kind: origin.as_str().to_owned(),
        file_name: file_name.map(str::to_owned),
        app: (!source_app.trim().is_empty()).then(|| source_app.to_owned()),
        project: project.map(str::to_owned),
        uri: uri.map(str::to_owned),
        conversation_id,
        message_id,
        message_role: None,
        confirmed_by: None,
        authorship: Some(authorship.as_str().to_owned()),
    }
}

pub(crate) fn map_op_receipt(store: &VaultStore, op: &OpReceipt) -> UiReceipt {
    let changes = store.op_changes(&op.op_id).unwrap_or_default();
    let first = changes.first();
    let memory_id = first
        .and_then(|c| c.record_key.as_ref().map(|k| k.id.clone()))
        .or_else(|| {
            op.touched_paths
                .first()
                .and_then(|p| store.read_wiki(p).ok().map(|d| d.record_key.id))
        });
    let before_version = first.and_then(|c| c.before_sha256.clone());
    let after_version = first.and_then(|c| c.after_sha256.clone());
    UiReceipt {
        op_id: Some(op.op_id.clone()),
        batch_id: op.batch_id.clone(),
        turn_id: op.turn_id.clone(),
        summary: Some(op.summary.clone()),
        reason: None,
        status: op.status.as_str().to_owned(),
        request_id: op.request_id.clone(),
        capture_id: op.raw_ids.first().cloned(),
        before_version,
        memory_id,
        after_version,
        action: op.action.as_str().to_owned(),
        raw_ids: op.raw_ids.clone(),
        touched_paths: op.touched_paths.clone(),
        created_at: op.created_at,
    }
}

fn map_change_entry(entry: ChangeEntry) -> UiChangeEntry {
    let title = entry
        .after_meta
        .as_ref()
        .map(|m| m.title.clone())
        .or_else(|| entry.before_meta.as_ref().map(|m| m.title.clone()))
        .or_else(|| Some(entry.rel_path.clone()));
    UiChangeEntry {
        rel_path: Some(entry.rel_path),
        record_key: entry.record_key.map(UiRecordKey::from_core),
        op: entry.op,
        title,
        before_sha256: entry.before_sha256,
        after_sha256: entry.after_sha256,
        before_meta: entry.before_meta,
        after_meta: entry.after_meta,
        before_body: entry.before_body,
        after_body: entry.after_body,
        blob_pruned: entry.blob_pruned,
    }
}

fn map_undo_conflict(c: UndoConflict) -> UiUndoConflict {
    UiUndoConflict {
        rel_path: Some(c.rel_path),
        record_key: c.record_key.map(UiRecordKey::from_core),
        title: c.title,
        reason: c.reason,
    }
}

fn resolve_wiki_by_ui_key(
    store: &VaultStore,
    key: &UiRecordKey,
) -> memivy_core::vault::Result<WikiPageDetail> {
    if let Some(ref rel) = key.rel_path
        && let Ok(detail) = store.read_wiki(rel)
    {
        return Ok(detail);
    }
    if let Ok(detail) = store.read_wiki_by_id(&key.id) {
        return Ok(detail);
    }
    store.read_wiki(&key.id)
}

fn resolve_wiki_rel_path_by_ui_key(
    store: &VaultStore,
    key: &UiRecordKey,
) -> memivy_core::vault::Result<String> {
    if let Some(ref rel) = key.rel_path
        && let Ok(norm) = normalize_rel_path(rel)
        && norm.starts_with("wiki/")
    {
        return Ok(norm);
    }
    if let Some(rel) = store.cache_db().resolve_wiki_path_by_id(&key.id)? {
        return Ok(rel);
    }
    if let Ok(norm) = normalize_rel_path(&key.id)
        && norm.starts_with("wiki/")
    {
        return Ok(norm);
    }
    Err(VaultError::Unavailable)
}

fn find_trash_item(store: &VaultStore, key: &UiRecordKey) -> memivy_core::vault::Result<TrashItem> {
    let items = store.list_trash()?;
    items
        .into_iter()
        .find(|item| {
            item.id == key.id
                || item.trash_name == key.id
                || key
                    .rel_path
                    .as_deref()
                    .is_some_and(|rp| item.original_rel_path == rp || item.trash_name == rp)
        })
        .ok_or(VaultError::Unavailable)
}

fn first_source_origin(store: &VaultStore, detail: &WikiPageDetail) -> Option<UiOrigin> {
    if detail.has_imported {
        for src in &detail.sources {
            if src.authorship == Some(Authorship::ImportedUnknown)
                && let Ok(raw) = store.read_raw(&src.raw_id)
            {
                return Some(raw_origin_to_ui(
                    raw.frontmatter.origin,
                    &raw.frontmatter.source_app,
                    raw.frontmatter.authorship,
                    raw.frontmatter.project.as_deref(),
                    raw.frontmatter.session_uri.as_deref(),
                    raw.frontmatter.file_name.as_deref(),
                ));
            }
        }
    }
    if let Some(src) = detail.sources.first()
        && let Ok(raw) = store.read_raw(&src.raw_id)
    {
        return Some(raw_origin_to_ui(
            raw.frontmatter.origin,
            &raw.frontmatter.source_app,
            raw.frontmatter.authorship,
            raw.frontmatter.project.as_deref(),
            raw.frontmatter.session_uri.as_deref(),
            raw.frontmatter.file_name.as_deref(),
        ));
    }
    None
}

fn wiki_page_matches_filters(
    store: &VaultStore,
    detail: &WikiPageDetail,
    origin_filter: Option<&str>,
    project_filter: Option<&str>,
    since: Option<i64>,
    until: Option<i64>,
    exclude_collection: Option<&str>,
) -> bool {
    if let Some(ex) = exclude_collection
        && detail.collections.iter().any(|c| c == ex)
    {
        return false;
    }
    if let Some(s) = since
        && detail.updated_at < s
    {
        return false;
    }
    if let Some(u) = until
        && detail.updated_at >= u
    {
        return false;
    }
    if let Some(orig) = origin_filter {
        let wanted = RawOrigin::parse(orig);
        let matches_origin = detail
            .sources
            .iter()
            .any(|src| wanted.is_some() && src.origin == wanted);
        if !matches_origin {
            return false;
        }
    }
    if let Some(proj) = project_filter {
        let matches_proj = detail.sources.iter().any(|src| {
            store
                .read_raw(&src.raw_id)
                .ok()
                .and_then(|r| r.frontmatter.project)
                .is_some_and(|p| p == proj)
        });
        if !matches_proj {
            return false;
        }
    }
    true
}

fn build_wiki_detail(
    store: &VaultStore,
    detail: WikiPageDetail,
    include_archives: bool,
) -> UiDetail {
    let rel_path = detail.record_key.rel_path.clone();
    let page_id = detail.record_key.id.clone();
    let ops = store.page_history(&rel_path, 50).unwrap_or_default();
    let latest_op = ops.first();
    let external_modified = latest_op.is_some_and(|op| op.actor == OpActor::External);
    let current_actor = match latest_op.map(|o| o.actor) {
        Some(OpActor::External) => "external",
        Some(OpActor::Ai) => "ai",
        _ => "user",
    };
    let current_reason = latest_op
        .map(|o| o.action.as_str().to_owned())
        .unwrap_or_else(|| "create".into());
    let capture_ids: Vec<String> = detail.sources.iter().map(|s| s.raw_id.clone()).collect();

    let current = UiVersion {
        id: detail.content_sha256.clone(),
        memory_id: page_id.clone(),
        parent_id: latest_op.and_then(|op| {
            store
                .op_changes(&op.op_id)
                .ok()
                .and_then(|chs| chs.into_iter().find(|c| c.rel_path == rel_path))
                .and_then(|c| c.before_sha256)
        }),
        title: detail.title.clone(),
        body: detail.body.clone(),
        actor: current_actor.into(),
        reason: current_reason,
        created_at: detail.updated_at,
        capture_ids: capture_ids.clone(),
    };

    let mut history = Vec::new();
    if include_archives {
        for op in &ops {
            let Ok(changes) = store.op_changes(&op.op_id) else {
                continue;
            };
            let Some(ch) = changes.into_iter().find(|c| c.rel_path == rel_path) else {
                continue;
            };
            let Some(after_sha) = ch.after_sha256.clone() else {
                continue;
            };
            let title = ch
                .after_meta
                .as_ref()
                .map(|m| m.title.clone())
                .unwrap_or_else(|| detail.title.clone());
            let body = ch.after_body.unwrap_or_default();
            history.push(UiVersion {
                id: after_sha,
                memory_id: page_id.clone(),
                parent_id: ch.before_sha256,
                title,
                body,
                actor: match op.actor {
                    OpActor::External => "external",
                    OpActor::Ai => "ai",
                    OpActor::User | OpActor::Mcp => "user",
                }
                .into(),
                reason: op.action.as_str().to_owned(),
                created_at: op.created_at,
                capture_ids: op.raw_ids.clone(),
            });
        }
        if history.is_empty() {
            history.push(current.clone());
        }
    }

    let source_count = detail.sources.len();
    let mut sources = Vec::new();
    if include_archives {
        for src in &detail.sources {
            if src.available
                && let Ok(raw) = store.read_raw(&src.raw_id)
            {
                let origin = raw_origin_to_ui(
                    raw.frontmatter.origin,
                    &raw.frontmatter.source_app,
                    raw.frontmatter.authorship,
                    raw.frontmatter.project.as_deref(),
                    raw.frontmatter.session_uri.as_deref(),
                    raw.frontmatter.file_name.as_deref(),
                );
                let conversation_available = origin
                    .conversation_id
                    .as_deref()
                    .map(|cid| load_topic(store, cid).is_ok());
                sources.push(UiDetailSource {
                    id: src.raw_id.clone(),
                    capture: Some(UiRaw {
                        id: raw.record_key.id,
                        text: raw.body,
                        origin,
                        created_at: raw.created_at,
                    }),
                    conversation_available,
                });
            } else {
                sources.push(UiDetailSource {
                    id: src.raw_id.clone(),
                    capture: None,
                    conversation_available: None,
                });
            }
        }
    }

    UiDetail {
        key: UiRecordKey::memory(page_id, Some(rel_path.clone())),
        state: "active".into(),
        title: detail.title,
        body: detail.body,
        rel_path: Some(rel_path),
        content_sha256: Some(detail.content_sha256),
        evicted_in_icloud: detail.evicted_in_icloud,
        external_modified,
        current,
        history_count: ops.len().max(1),
        history,
        source_count,
        sources,
    }
}

fn build_raw_as_detail(raw: RawNoteDetail) -> UiDetail {
    let title = raw
        .frontmatter
        .title
        .clone()
        .or(raw.frontmatter.file_name.clone())
        .unwrap_or_else(|| raw.record_key.id.clone());
    let origin = raw_origin_to_ui(
        raw.frontmatter.origin,
        &raw.frontmatter.source_app,
        raw.frontmatter.authorship,
        raw.frontmatter.project.as_deref(),
        raw.frontmatter.session_uri.as_deref(),
        raw.frontmatter.file_name.as_deref(),
    );
    let current = UiVersion {
        id: raw.content_sha256.clone(),
        memory_id: raw.record_key.id.clone(),
        parent_id: None,
        title: title.clone(),
        body: raw.body.clone(),
        actor: "user".into(),
        reason: "capture".into(),
        created_at: raw.created_at,
        capture_ids: vec![raw.record_key.id.clone()],
    };
    UiDetail {
        key: UiRecordKey::memory(
            raw.record_key.id.clone(),
            Some(raw.record_key.rel_path.clone()),
        ),
        state: "active".into(),
        title,
        body: raw.body.clone(),
        rel_path: Some(raw.record_key.rel_path),
        content_sha256: Some(raw.content_sha256),
        evicted_in_icloud: raw.evicted_in_icloud,
        external_modified: false,
        current: current.clone(),
        history: vec![current],
        history_count: 1,
        source_count: 1,
        sources: vec![UiDetailSource {
            id: raw.record_key.id.clone(),
            capture: Some(UiRaw {
                id: raw.record_key.id,
                text: raw.body,
                origin,
                created_at: raw.created_at,
            }),
            conversation_available: None,
        }],
    }
}

fn build_trashed_detail(
    store: &VaultStore,
    item: &TrashItem,
) -> memivy_core::vault::Result<UiDetail> {
    let abs = layout::safe_vault_join(store.vault_root(), &format!(".trash/{}", item.trash_name))?;
    let text = fs::read_to_string(&abs).unwrap_or_else(|_| item.snippet.clone());
    let body = frontmatter::split_frontmatter(&text).body.to_owned();
    let key = match item.kind {
        RecordKind::Wiki => {
            UiRecordKey::memory(item.id.clone(), Some(item.original_rel_path.clone()))
        }
        RecordKind::Raw => UiRecordKey::raw(item.id.clone(), Some(item.original_rel_path.clone())),
    };
    let current = UiVersion {
        id: item.trash_name.clone(),
        memory_id: item.id.clone(),
        parent_id: None,
        title: item.title.clone(),
        body: body.clone(),
        actor: "user".into(),
        reason: "trash".into(),
        created_at: item.trashed_at,
        capture_ids: Vec::new(),
    };
    Ok(UiDetail {
        key,
        state: "trashed".into(),
        title: item.title.clone(),
        body,
        rel_path: Some(item.original_rel_path.clone()),
        content_sha256: None,
        evicted_in_icloud: false,
        external_modified: false,
        current,
        history: Vec::new(),
        history_count: 0,
        source_count: 0,
        sources: Vec::new(),
    })
}

// =============================================================================
// Background FSEvents VaultWatcher & Auto-Compile IngestCoalescer
// =============================================================================

fn start_vault_watcher(app: tauri::AppHandle, store: VaultStore) -> Option<VaultWatcher> {
    let cb_app = app.clone();
    store
        .start_watcher(move || {
            let _ = cb_app.emit("resources-changed", ());
            if let Some(ws) = cb_app.try_state::<Workspace>() {
                ws.enqueue_auto_ingest_pending(&cb_app);
            }
        })
        .ok()
}

fn start_ingest_worker(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        let coalescer = app.state::<Workspace>().ingest_coalescer.clone();
        loop {
            let batch = coalescer.next_batch().await;
            let state = app.state::<Workspace>();
            if state.exiting.load(Ordering::SeqCst) {
                break;
            }
            // Release queued tracking as we claim this batch.
            {
                let mut queued = state.queued_raws.lock().unwrap();
                for id in &batch {
                    queued.remove(id);
                }
            }
            // Interactive turns and voice take precedence; pause briefly if busy.
            let mut waited = 0;
            while (state.tasks.lock().is_ok_and(|t| !t.is_empty())
                || app.state::<crate::voice::Voice>().0.active())
                && waited < 20
            {
                tokio::time::sleep(Duration::from_millis(250)).await;
                waited += 1;
            }
            if state.exiting.load(Ordering::SeqCst) {
                break;
            }
            let Ok(_update_work) = crate::updates::work() else {
                continue;
            };
            let store = state.store();
            if !store.state_db().auto_compile().unwrap_or(true) {
                continue;
            }
            let Ok(config) = crate::models::read_llm(&state) else {
                continue;
            };
            let active_ids: Vec<String> = {
                let mut compiling = state.compiling_raws.lock().unwrap();
                batch
                    .into_iter()
                    .filter(|id| {
                        // Only compile notes still pending & non-imported.
                        let still_pending = store.read_raw(id).is_ok_and(|r| {
                            r.status == RawCompileStatus::Pending
                                && r.frontmatter.origin != RawOrigin::Imported
                                && r.frontmatter.authorship == Authorship::User
                        });
                        still_pending && compiling.insert(id.clone())
                    })
                    .collect()
            };
            if active_ids.is_empty() {
                continue;
            }
            let _ = store.cache_db().emit_ui_change("inbox", "*", false);
            let _ = app.emit("resources-changed", ());
            let language = crate::i18n::language(&app);
            let _ = wiki_agent::run_ingest(&store, &config, &active_ids, None, &language).await;
            {
                let mut compiling = state.compiling_raws.lock().unwrap();
                for id in &active_ids {
                    compiling.remove(id);
                }
            }
            let _ = store.cache_db().emit_ui_change("inbox", "*", false);
            let _ = app.emit("resources-changed", ());
        }
    });
}

// =============================================================================
// Vault Management Commands (New in Phase 3)
// =============================================================================

#[tauri::command]
async fn vault_info(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<VaultInfo> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || store.vault_info(None)).await
}

#[tauri::command]
async fn vault_reveal(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    rel_path: Option<String>,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    let target = blocking(move || {
        let vault_root = fs::canonicalize(store.vault_root())?;
        match rel_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok((vault_root, false)),
            Some(rel) => {
                let joined = layout::safe_vault_join(&vault_root, rel)?;
                let canonical = fs::canonicalize(&joined).map_err(|_| VaultError::Unavailable)?;
                if !canonical.starts_with(&vault_root) {
                    return Err(VaultError::Invalid);
                }
                Ok((canonical, true))
            }
        }
    })
    .await?;

    crate::updates::spawn_blocking(move || {
        let mut cmd = Command::new("/usr/bin/open");
        if target.1 {
            cmd.arg("-R");
        }
        cmd.arg(&target.0);
        let status = cmd.status().map_err(|_| HostError::new("io"))?;
        if status.success() {
            Ok(())
        } else {
            Err(HostError::new("operation_failed"))
        }
    })
    .await
    .map_err(|_| HostError::new("operation_failed"))?
}

async fn pick_folder_panel(app: &tauri::AppHandle) -> HostResult<Option<PathBuf>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        use objc2_app_kit::{NSModalResponseOK, NSOpenPanel};
        let mtm = objc2::MainThreadMarker::new().expect("main thread");
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseDirectories(true);
        panel.setCanChooseFiles(false);
        panel.setCanCreateDirectories(true);
        panel.setAllowsMultipleSelection(false);
        let path = if panel.runModal() == NSModalResponseOK {
            panel
                .URL()
                .and_then(|u| u.path())
                .map(|p| PathBuf::from(p.to_string()))
        } else {
            None
        };
        let _ = tx.send(path);
    })
    .map_err(|_| HostError::new("file_dialog_failed"))?;
    rx.await.map_err(|_| HostError::new("file_dialog_failed"))
}

#[tauri::command]
async fn vault_pick_folder(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    mode: String,
) -> HostResult<Option<VaultInfo>> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let switch_mode = match mode.as_str() {
        "move" => VaultSwitchMode::Move,
        "switch" => VaultSwitchMode::Switch,
        _ => return Err(HostError::new("invalid")),
    };
    if state.has_active_work(&app) {
        return Err(HostError::new("busy"));
    }
    let Some(target) = pick_folder_panel(&app).await? else {
        return Ok(None);
    };
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| HostError::new("io"))?;
    let prod_vault = state
        .is_dev
        .then(|| crate::storage::production_vault_path(&home))
        .flatten();

    // Pause watcher before acquiring exclusive MCP/write locks and swapping VaultStore.
    state.pause_watcher();
    let old_store = state.store();
    let switched = blocking(move || {
        let next = old_store.switch_vault(&target, switch_mode, &home, prod_vault.as_deref())?;
        let info = next.vault_info(None)?;
        Ok((next, info))
    })
    .await;

    match switched {
        Ok((new_store, info)) => {
            state.swap_store(&app, new_store);
            if switch_mode == VaultSwitchMode::Switch {
                crate::desktop::reset_topic_on_vault_switch(&app);
            }
            let _ = app.emit("resources-changed", ());
            Ok(Some(info))
        }
        Err(error) => {
            state.restart_watcher(&app);
            Err(error)
        }
    }
}

#[tauri::command]
async fn vault_migrate_legacy(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    target_path: Option<String>,
    clean_obsolete_embedding_cache: bool,
) -> HostResult<UiVaultMigrateResult> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    if state.has_active_work(&app) {
        return Err(HostError::new("busy"));
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| HostError::new("io"))?;
    let app_dir = state.app_dir.clone();
    let is_dev = state.is_dev;
    let current_store = state.store();
    let target = match target_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(p) => PathBuf::from(p),
        None => current_store.vault_root().to_path_buf(),
    };
    if is_dev {
        layout::ensure_dev_not_touching_prod(&target, &home)?;
    }

    // Dev/QA instances must NEVER delete the shared production model cache.
    let allow_clean_embedding_cache = clean_obsolete_embedding_cache && !is_dev;
    // Per #32 critic handoff note: pause watcher and acquire exclusive MCP + write gates
    // before running `migrate_legacy_db()`, then reopen/reload `VaultStore` cleanly.
    state.pause_watcher();
    let local_dir = current_store.vault_local_dir().to_path_buf();
    let migrated = blocking(move || {
        let _mcp_gate = locks::mcp_root_lock(&app_dir, true)?;
        let _write_gate = locks::vault_write_lock(&local_dir, locks::VAULT_WRITE_LOCK_TIMEOUT)?;
        let res = migrate_legacy_db(&app_dir, &target, allow_clean_embedding_cache, None)?;
        drop(_write_gate);
        drop(_mcp_gate);
        let reopened = VaultStore::open(&app_dir, Some(&target), is_dev)?;
        Ok((reopened, res))
    })
    .await;

    match migrated {
        Ok((reopened, res)) => {
            state.swap_store(&app, reopened);
            crate::desktop::reset_topic_on_vault_switch(&app);
            let _ = app.emit("resources-changed", ());
            Ok(UiVaultMigrateResult {
                migrated_wiki: res.migrated_wiki,
                migrated_raw: res.migrated_raw,
                skipped: 0,
                backup_path: res.backup_path.to_string_lossy().into_owned(),
                freed_embedding_bytes: res.freed_embedding_cache_bytes,
            })
        }
        Err(error) => {
            state.restart_watcher(&app);
            Err(error)
        }
    }
}

// =============================================================================
// Raw Inbox Commands (New in Phase 3)
// =============================================================================

#[tauri::command]
async fn raw_list(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    filter: String,
    query: String,
    offset: usize,
    limit: usize,
) -> HostResult<UiRawPage> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    let compiling: HashSet<String> = state.compiling_raws.lock().unwrap().clone();
    blocking(move || {
        let limit = limit.clamp(1, 100);
        let q_opt = (!query.trim().is_empty()).then(|| query.trim().to_owned());

        let (raw_items, next_offset, pending_count) = if filter == "skipped" {
            // Skipped tab includes both `raw_only` and `undone` overrides.
            let all = store.list_raw(&RawListQuery {
                status: None,
                query: q_opt,
                offset: 0,
                limit: 500,
                ..Default::default()
            })?;
            let filtered: Vec<_> = all
                .items
                .into_iter()
                .filter(|r| {
                    matches!(
                        r.status,
                        RawCompileStatus::RawOnly | RawCompileStatus::Undone
                    )
                })
                .collect();
            let total = filtered.len();
            let page: Vec<_> = filtered.into_iter().skip(offset).take(limit).collect();
            let next = (offset + page.len() < total).then_some(offset + page.len());
            (page, next, all.pending_count)
        } else {
            let status = match filter.as_str() {
                "all" => None,
                "pending" => Some(RawCompileStatus::Pending),
                "compiled" => Some(RawCompileStatus::Compiled),
                "compile_failed" => Some(RawCompileStatus::CompileFailed),
                _ => return Err(VaultError::Invalid),
            };
            let page = store.list_raw(&RawListQuery {
                status,
                query: q_opt,
                offset,
                limit,
                ..Default::default()
            })?;
            (page.items, page.next_offset, page.pending_count)
        };

        let mut items = Vec::with_capacity(raw_items.len());
        for summary in raw_items {
            let detail = store.read_raw(&summary.raw_id).ok();
            let text = detail
                .as_ref()
                .map(|d| d.body.clone())
                .unwrap_or_else(|| summary.snippet.clone());
            let context = detail.as_ref().and_then(|d| d.frontmatter.context.clone());
            let uri = detail
                .as_ref()
                .and_then(|d| d.frontmatter.session_uri.clone());
            let compiled_pages: Vec<UiCompiledPageRef> = summary
                .compiled_wiki_paths
                .iter()
                .filter_map(|p| store.read_wiki(p).ok())
                .map(|d| UiCompiledPageRef {
                    id: d.record_key.id,
                    rel_path: d.record_key.rel_path,
                    title: d.title,
                })
                .collect();
            let status_str = if compiling.contains(&summary.raw_id) {
                "compiling".to_owned()
            } else {
                summary.status.as_str().to_owned()
            };
            items.push(UiRawItem {
                id: summary.raw_id,
                rel_path: summary.record_key.rel_path,
                text,
                snippet: summary.snippet,
                title: summary.title,
                context,
                origin: raw_origin_to_ui(
                    summary.origin,
                    &summary.source_app,
                    summary.authorship,
                    summary.project.as_deref(),
                    uri.as_deref(),
                    summary.file_name.as_deref(),
                ),
                created_at: summary.created_at,
                status: status_str,
                error_code: summary
                    .error_code
                    .as_deref()
                    .map(|code| map_agent_code_to_host_error(code).code.to_owned()),
                compiled_pages,
            });
        }

        Ok(UiRawPage {
            items,
            next_offset,
            pending_count,
        })
    })
    .await
}

#[tauri::command]
async fn raw_compile(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    raw_ids: Option<Vec<String>>,
) -> HostResult<UiRawCompileResult> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let config = read_model(&state)?;
    let store = state.store();

    let targets: Vec<String> = match raw_ids {
        Some(ids) if !ids.is_empty() => ids,
        _ => {
            let s = store.clone();
            blocking(move || {
                let page = s.list_raw(&RawListQuery {
                    status: Some(RawCompileStatus::Pending),
                    limit: 100,
                    ..Default::default()
                })?;
                Ok(page.items.into_iter().map(|i| i.raw_id).collect())
            })
            .await?
        }
    };

    if targets.is_empty() {
        let info = store.vault_info(None)?;
        return Ok(UiRawCompileResult {
            topic: None,
            receipt: None,
            compiled_count: 0,
            remaining_pending: info.pending_count,
        });
    }

    {
        let mut compiling = state.compiling_raws.lock().unwrap();
        for id in &targets {
            compiling.insert(id.clone());
        }
    }
    let _ = store.cache_db().emit_ui_change("inbox", "*", false);
    let _ = app.emit("resources-changed", ());

    struct CompilingGuard {
        set: Arc<Mutex<HashSet<String>>>,
        ids: Vec<String>,
        cancel_slot: Arc<Mutex<Option<Arc<AtomicBool>>>>,
        cancel_flag: Arc<AtomicBool>,
    }
    impl Drop for CompilingGuard {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.set.lock() {
                for id in &self.ids {
                    guard.remove(id);
                }
            }
            if let Ok(mut slot) = self.cancel_slot.lock()
                && slot
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, &self.cancel_flag))
            {
                *slot = None;
            }
        }
    }
    let cancel_flag = Arc::new(AtomicBool::new(false));
    if let Ok(mut slot) = state.raw_compile_cancel.lock() {
        if let Some(prev) = slot.as_ref() {
            prev.store(true, Ordering::SeqCst);
        }
        *slot = Some(Arc::clone(&cancel_flag));
    }
    let _guard = CompilingGuard {
        set: state.compiling_raws.clone(),
        ids: targets.clone(),
        cancel_slot: state.raw_compile_cancel.clone(),
        cancel_flag: Arc::clone(&cancel_flag),
    };

    let language = crate::i18n::language(&app);
    let progress_app = app.clone();
    let outcome = wiki_agent::run_batch_ingest(
        &store,
        &config,
        &targets,
        &language,
        Some(Arc::clone(&cancel_flag)),
        move |_| {
            let _ = progress_app.emit("resources-changed", ());
        },
    )
    .await;

    drop(_guard);
    let _ = store.cache_db().emit_ui_change("inbox", "*", false);
    let _ = app.emit("resources-changed", ());

    if outcome.compiled_count == 0
        && outcome.raw_only_count == 0
        && outcome.deferred_raw_ids.is_empty()
        && let Some((_, err_code)) = outcome.failed_raw_ids.first()
    {
        return Err(map_agent_code_to_host_error(err_code));
    }

    let receipt = outcome.receipts.last().map(|r| map_op_receipt(&store, r));
    let remaining_pending = store.vault_info(None).map(|i| i.pending_count).unwrap_or(0);

    Ok(UiRawCompileResult {
        topic: None,
        receipt,
        compiled_count: outcome.compiled_count,
        remaining_pending,
    })
}

#[tauri::command]
fn raw_compile_cancel(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<()> {
    require_main(&window)?;
    if let Ok(slot) = state.raw_compile_cancel.lock()
        && let Some(flag) = slot.as_ref()
    {
        flag.store(true, Ordering::SeqCst);
    }
    Ok(())
}

fn map_agent_code_to_host_error(code: &str) -> HostError {
    match code {
        "network" => HostError::new("model_network"),
        "authentication" => HostError::new("model_authentication"),
        "rate_limit" => HostError::new("model_rate_limit"),
        "tools_unsupported" => HostError::new("model_tools_unsupported"),
        "agent_budget" => HostError::new("agent_budget"),
        "conflict" => HostError::new("conflict"),
        "cloud_file_unavailable" => HostError::new("cloud_file_unavailable"),
        "source_unavailable" => HostError::new("discussion_source_unavailable"),
        "invalid_answer" => HostError::new("discussion_invalid_answer"),
        "cli_not_found" => HostError::new("cli_not_found"),
        "cli_auth_required" => HostError::new("cli_auth_required"),
        "cli_security_violation" => HostError::new("cli_security_violation"),
        "cancelled" => HostError::new("cancelled"),
        other => HostError::from(other),
    }
}

#[tauri::command]
async fn raw_skip(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    raw_id: String,
    skip: bool,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || {
        if skip {
            store.set_raw_override(&raw_id, RawOverrideStatus::RawOnly, "Skipped by user", None)?;
            store.clear_compile_error(&raw_id)?;
        } else {
            store.clear_raw_override(&raw_id)?;
        }
        Ok(())
    })
    .await?;
    let _ = app.emit("resources-changed", ());
    Ok(())
}

#[derive(Serialize)]
struct TrashRevision {
    revision: i64,
}

#[tauri::command]
async fn raw_trash(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    raw_id: String,
    confirmed: bool,
) -> HostResult<Option<TrashRevision>> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || {
        store.trash_raw(&raw_id, confirmed)?;
        Ok(())
    })
    .await?;
    let _ = app.emit("resources-changed", ());
    Ok(Some(TrashRevision { revision: 1 }))
}

// =============================================================================
// Lint Commands (New in Phase 3)
// =============================================================================

const LINT_ORIGIN_JSON: &str = r#"{"kind":"lint"}"#;

fn emit_vault_reset_changes(store: &VaultStore) {
    for domain in ["vault", "wiki", "inbox", "collection", "discussion"] {
        let _ = store.cache_db().emit_ui_change(domain, "*", false);
    }
}

fn is_lint_turn(execution: &TurnExecution) -> bool {
    execution
        .input_origin
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
        .and_then(|v| v.get("kind").and_then(|k| k.as_str()).map(str::to_owned))
        .is_some_and(|kind| kind == "lint")
}

fn launch_lint(
    app: tauri::AppHandle,
    state: &Workspace,
    execution: TurnExecution,
    collection_id: Option<String>,
    tasks: &mut HashMap<String, (String, tokio::task::AbortHandle)>,
) -> HostResult<()> {
    if execution.state != "processing" || tasks.contains_key(&execution.turn_id) {
        return Ok(());
    }
    let store = state.store();
    let config = validate_config(&state.config).and_then(|_| crate::models::read_llm(state));
    let config = match config {
        Ok(config) => config,
        Err(error) => {
            let code = if error.code == "model_required" {
                "agent_model_required"
            } else {
                error.code
            };
            wiki_agent::stop_turn(
                &store,
                &execution.turn_id,
                &execution.attempt_id,
                "failed",
                Some(code),
            )?;
            emit_discussion_ids(&app, &execution.conversation_id, &execution.turn_id);
            let _ = app.emit("resources-changed", ());
            return Ok(());
        }
    };

    let language = crate::i18n::language(&app);
    let update_work = crate::updates::work()?;
    let turn_id = execution.turn_id.clone();
    let attempt_id = execution.attempt_id.clone();
    let conv_id = execution.conversation_id.clone();
    let scoped_col = collection_id.filter(|s| !s.trim().is_empty());

    let task_turn_id = turn_id.clone();
    let task_attempt_id = attempt_id.clone();
    let task_conv_id = conv_id.clone();
    let task_app = app.clone();
    let task = tokio::spawn(async move {
        let _update_work = update_work;
        let emit_app = task_app.clone();
        let emit_conv = task_conv_id.clone();
        let emit_turn = task_turn_id.clone();
        let res = wiki_agent::run_lint(
            &store,
            &config,
            &task_turn_id,
            &task_attempt_id,
            scoped_col.as_deref(),
            &language,
            move |upd| {
                emit_discussion_ids(&emit_app, &emit_conv, &emit_turn);
                if upd.vault_changed {
                    let _ = emit_app.emit("resources-changed", ());
                }
            },
        )
        .await;
        match res {
            Ok(_) => {
                let _ = store.state_db().set_last_lint_at(now_ms());
            }
            Err(failure) => {
                let _ = wiki_agent::stop_turn(
                    &store,
                    &task_turn_id,
                    &task_attempt_id,
                    "failed",
                    Some(failure.code()),
                );
            }
        }
        if let Ok(mut guard) = task_app.state::<Workspace>().tasks.lock()
            && guard
                .get(&task_turn_id)
                .is_some_and(|(a, _)| a == &task_attempt_id)
        {
            guard.remove(&task_turn_id);
        }
        emit_discussion_ids(&task_app, &task_conv_id, &task_turn_id);
        let _ = task_app.emit("resources-changed", ());
    });

    tasks.insert(turn_id, (attempt_id, task.abort_handle()));
    Ok(())
}

#[tauri::command]
async fn lint_start(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    collection_id: Option<String>,
    scope: Option<String>,
) -> HostResult<UiTopic> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let _ = read_model(&state)?;
    let language = crate::i18n::language(&app);
    let scoped_col = if scope.as_deref() == Some("collection") {
        collection_id.filter(|s| !s.trim().is_empty())
    } else {
        None
    };

    let conv_id = uuid::Uuid::new_v4().to_string();
    let turn_id = uuid::Uuid::new_v4().to_string();
    let attempt_id = uuid::Uuid::new_v4().to_string();
    let title = if language == "zh-CN" {
        "整理体检"
    } else {
        "Library checkup"
    };
    let prompt = if language == "zh-CN" {
        "请对当前记忆库做一次整理体检，找出重复、矛盾、过长或过期的内容并给出可勾选的整理建议。"
    } else {
        "Please run a checkup on my memory library to find duplicates, contradictions, bloated pages, or stale notes and propose selectable updates."
    };

    let store = state.store();
    let (topic, execution) = {
        let conv = store
            .state_db()
            .create_conversation(&conv_id, title, scoped_col.as_deref())?;
        let execution = wiki_agent::begin_turn(
            &store,
            &turn_id,
            &attempt_id,
            &conv_id,
            prompt,
            &[],
            Some(LINT_ORIGIN_JSON),
        )?;
        (UiTopic::from(conv), execution)
    };

    let mut tasks = state
        .tasks
        .lock()
        .map_err(|_| HostError::new("discussion_unavailable"))?;
    launch_lint(app.clone(), &state, execution, scoped_col, &mut tasks)?;
    let _ = app.emit("resources-changed", ());
    Ok(topic)
}

#[tauri::command]
async fn lint_apply(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    topic_id: String,
    turn_id: String,
    finding_ids: Vec<String>,
    request_id: String,
) -> HostResult<UiLintApplyResult> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    let tid = topic_id.clone();
    let trn = turn_id.clone();
    let result = blocking(move || {
        let applied =
            wiki_agent::apply_lint_findings(&store, &tid, &trn, &finding_ids, &request_id)?;
        Ok(UiLintApplyResult {
            receipt: applied.receipt.as_ref().map(|r| map_op_receipt(&store, r)),
            conflicts: applied
                .conflicts
                .into_iter()
                .map(map_undo_conflict)
                .collect(),
        })
    })
    .await?;
    emit_discussion_ids(&app, &topic_id, &turn_id);
    let _ = app.emit("resources-changed", ());
    Ok(result)
}

// =============================================================================
// Discussion Commands
// =============================================================================

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscussionUpdateEvent {
    topic_id: String,
    input_id: String,
}

fn emit_discussion_ids(app: &tauri::AppHandle, topic_id: &str, turn_id: &str) {
    let _ = app.emit(
        "discussion-updated",
        DiscussionUpdateEvent {
            topic_id: topic_id.to_owned(),
            input_id: turn_id.to_owned(),
        },
    );
}

fn open_discussion_topic(
    store: &VaultStore,
    id: &str,
    title: &str,
    context: Vec<UiSource>,
    collection_id: Option<&str>,
) -> memivy_core::vault::Result<(UiTopic, bool)> {
    let (topic, created) = match load_topic(store, id) {
        Ok(existing) => (existing, false),
        Err(VaultError::Unavailable) => {
            let short: String = title.chars().take(60).collect();
            let conv = store.state_db().create_conversation(
                id,
                if short.trim().is_empty() {
                    "New discussion"
                } else {
                    &short
                },
                collection_id,
            )?;
            let _ = store
                .cache_db()
                .emit_ui_change("discussion", &conv.id, false);
            (UiTopic::from(conv), true)
        }
        Err(e) => return Err(e),
    };
    let draft_key = format!("discussion:{id}");
    if store.state_db().read_draft(&draft_key)?.is_none() {
        let draft = UiDraft {
            context_export: None,
            destination: None,
            key: draft_key.clone(),
            request_id: id.to_owned(),
            title: String::new(),
            body: String::new(),
            expected_version: None,
            context: Some(context),
            origin: None,
        };
        let payload = serde_json::to_string(&draft).map_err(|_| VaultError::Invalid)?;
        store.state_db().save_draft(&draft_key, &payload)?;
    }
    Ok((topic, created))
}

#[tauri::command]
async fn discussion_open(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    id: String,
    title: String,
    context: Vec<UiSource>,
    collection_id: Option<String>,
) -> HostResult<UiTopic> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    let (topic, created) = blocking(move || {
        open_discussion_topic(&store, &id, &title, context, collection_id.as_deref())
    })
    .await?;
    if created {
        let _ = app.emit("resources-changed", ());
    }
    Ok(topic)
}

#[tauri::command]
async fn discussion_topic(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    id: String,
) -> HostResult<UiTopic> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || load_topic(&store, &id)).await
}

fn resolve_raw_by_ui_source(store: &VaultStore, src: &UiSource) -> Option<RawNoteDetail> {
    src.rel_path
        .as_deref()
        .and_then(layout::raw_id_from_rel_path)
        .and_then(|rid| store.read_raw(&rid).ok())
        .or_else(|| store.read_raw(&src.id).ok())
        .or_else(|| layout::raw_id_from_rel_path(&src.id).and_then(|rid| store.read_raw(&rid).ok()))
        .or_else(|| find_raw_by_sha256(store, &src.id).ok().flatten())
}

fn resolve_focused_paths(store: &VaultStore, context: &[UiSource]) -> Vec<String> {
    let mut paths = Vec::new();
    for src in context {
        let resolved = match src.kind.as_str() {
            "wiki" => src
                .rel_path
                .as_deref()
                .and_then(|rp| store.read_wiki(rp).ok())
                .or_else(|| store.read_wiki_by_id(&src.id).ok())
                .or_else(|| store.read_wiki(&src.id).ok())
                .map(|d| d.record_key.rel_path),
            "raw" | "capture" => {
                resolve_raw_by_ui_source(store, src).map(|d| d.record_key.rel_path)
            }
            "version" => {
                // `version` ID in Vault mode is a wiki `content_sha256`/`page_id`/`rel_path`,
                // OR an imported `raw/` note's `content_sha256`/`raw_id` ("Organize with AI").
                src.rel_path
                    .as_deref()
                    .and_then(|rp| store.read_wiki(rp).ok())
                    .or_else(|| store.read_wiki_by_id(&src.id).ok())
                    .or_else(|| find_wiki_by_sha256(store, &src.id).ok().flatten())
                    .map(|d| d.record_key.rel_path)
                    .or_else(|| resolve_raw_by_ui_source(store, src).map(|d| d.record_key.rel_path))
            }
            _ => None,
        };
        if let Some(p) = resolved
            && !paths.contains(&p)
        {
            paths.push(p);
        }
    }
    paths
}

fn find_wiki_by_sha256(
    store: &VaultStore,
    sha256: &str,
) -> memivy_core::vault::Result<Option<WikiPageDetail>> {
    let mut offset = 0usize;
    loop {
        let page = store.list_wiki(&WikiListQuery {
            offset,
            limit: 200,
            ..Default::default()
        })?;
        if let Some(item) = page.items.iter().find(|item| item.content_sha256 == sha256) {
            return store.read_wiki(&item.record_key.rel_path).map(Some);
        }
        match page.next_offset {
            Some(next) if next > offset => offset = next,
            _ => return Ok(None),
        }
    }
}

fn find_raw_by_sha256(
    store: &VaultStore,
    sha256: &str,
) -> memivy_core::vault::Result<Option<RawNoteDetail>> {
    let mut offset = 0usize;
    loop {
        let page = store.list_raw(&RawListQuery {
            offset,
            limit: 200,
            ..Default::default()
        })?;
        for item in &page.items {
            if let Ok(detail) = store.read_raw(&item.raw_id)
                && detail.content_sha256 == sha256
            {
                return Ok(Some(detail));
            }
        }
        match page.next_offset {
            Some(next) if next > offset => offset = next,
            _ => return Ok(None),
        }
    }
}

fn persist_discussion_input(
    store: &VaultStore,
    id: &str,
    topic_id: &str,
    text: &str,
    context: &[UiSource],
    collection_id: Option<&str>,
    origin: Option<&UiOrigin>,
) -> memivy_core::vault::Result<(UiTopic, TurnExecution)> {
    match wiki_agent::turn_execution(store, id) {
        Ok(saved) => {
            if saved.conversation_id != topic_id || saved.input_text != text {
                return Err(VaultError::RequestConflict);
            }
            return Ok((load_topic(store, topic_id)?, saved));
        }
        Err(VaultError::Unavailable) => {}
        Err(error) => return Err(error),
    }
    let topic = match load_topic(store, topic_id) {
        Ok(topic) => topic,
        Err(VaultError::Unavailable) => {
            let short: String = text.trim().chars().take(60).collect();
            UiTopic::from(store.state_db().create_conversation(
                topic_id,
                if short.is_empty() {
                    "New discussion"
                } else {
                    &short
                },
                collection_id,
            )?)
        }
        Err(error) => return Err(error),
    };
    let focused = resolve_focused_paths(store, context);
    let origin_json = origin.and_then(|o| serde_json::to_string(o).ok());
    let attempt_id = uuid::Uuid::new_v4().to_string();
    let execution = wiki_agent::begin_turn(
        store,
        id,
        &attempt_id,
        &topic.id,
        text,
        &focused,
        origin_json.as_deref(),
    )?;
    Ok((topic, execution))
}

fn fail_unlaunched_input(
    store: &VaultStore,
    tasks: &HashMap<String, (String, tokio::task::AbortHandle)>,
    input: &str,
    code: &str,
) -> memivy_core::vault::Result<TurnExecution> {
    let execution = wiki_agent::turn_execution(store, input)?;
    let running = tasks
        .get(input)
        .is_some_and(|(attempt, task)| attempt == &execution.attempt_id && !task.is_finished());
    if execution.state == "processing" && !running {
        wiki_agent::stop_turn(store, input, &execution.attempt_id, "failed", Some(code))?;
    }
    Ok(execution)
}

fn launch_discussion(
    app: tauri::AppHandle,
    state: &Workspace,
    execution: TurnExecution,
    quick: bool,
    tasks: &mut HashMap<String, (String, tokio::task::AbortHandle)>,
) -> HostResult<()> {
    if execution.state != "processing" || tasks.contains_key(&execution.turn_id) {
        return Ok(());
    }
    let store = state.store();
    let config = validate_config(&state.config).and_then(|_| crate::models::read_llm(state));
    let config = match config {
        Ok(config) => config,
        Err(error) => {
            // Even without a configured model, quick entry saves the user's words to `raw/`
            // offline (<100ms) so nothing is ever lost and the leaf toast shows savedPending.
            if quick {
                let _ = store.capture_raw(&CaptureRawRequest {
                    request_id: Some(execution.turn_id.clone()),
                    text: execution.input_text.clone(),
                    origin: RawOrigin::User,
                    source_app: "Memivy".into(),
                    authorship: Authorship::User,
                    project: None,
                    session_uri: None,
                    file_name: None,
                    title: None,
                    context: None,
                });
                let pending_app = app.clone();
                let pending_topic = execution.conversation_id.clone();
                tauri::async_runtime::spawn(async move {
                    let _ =
                        crate::desktop::record_completed(&pending_app, &pending_topic, None, true)
                            .await;
                });
            }
            let code = if error.code == "model_required" {
                "agent_model_required"
            } else {
                error.code
            };
            wiki_agent::stop_turn(
                &store,
                &execution.turn_id,
                &execution.attempt_id,
                "failed",
                Some(code),
            )?;
            emit_discussion_ids(&app, &execution.conversation_id, &execution.turn_id);
            let _ = app.emit("resources-changed", ());
            return Ok(());
        }
    };
    let turn_id = execution.turn_id.clone();
    let attempt_id = execution.attempt_id.clone();
    let answer_language = crate::i18n::language(&app);
    let update_work = crate::updates::work()?;
    let task = tokio::spawn(async move {
        let _update_work = update_work;
        let update_app = app.clone();
        let update_conv = execution.conversation_id.clone();
        let update_turn = execution.turn_id.clone();
        if let Err(failure) = wiki_agent::run_discussion(
            &store,
            &config,
            &execution.turn_id,
            &execution.attempt_id,
            &answer_language,
            DiscussionOptions::default(),
            move |upd| {
                emit_discussion_ids(&update_app, &update_conv, &update_turn);
                if upd.vault_changed {
                    let _ = update_app.emit("resources-changed", ());
                }
            },
        )
        .await
        {
            let _ = wiki_agent::stop_turn(
                &store,
                &execution.turn_id,
                &execution.attempt_id,
                "failed",
                Some(failure.code()),
            );
        }
        if let Ok(mut tasks) = app.state::<Workspace>().tasks.lock()
            && tasks
                .get(&execution.turn_id)
                .is_some_and(|(attempt, _)| attempt == &execution.attempt_id)
        {
            tasks.remove(&execution.turn_id);
        }
        emit_discussion_ids(&app, &execution.conversation_id, &execution.turn_id);
        let _ = app.emit("resources-changed", ());
        if quick
            && let Ok(result) = wiki_agent::turn_execution(&store, &execution.turn_id)
            && result.state == "complete"
            && let Ok(receipts) = store.turn_receipts(&execution.turn_id)
            && let Some(rec) = receipts.iter().find(|r| r.status == OpStatus::Applied)
        {
            let page_id = rec
                .touched_paths
                .first()
                .and_then(|p| store.read_wiki(p).ok().map(|d| d.record_key.id));
            let _ =
                crate::desktop::record_completed(&app, &execution.conversation_id, page_id, false)
                    .await;
        }
        if matches!(
            wiki_agent::generate_title(&store, &config, &execution.turn_id).await,
            Ok(true)
        ) {
            emit_discussion_ids(&app, &execution.conversation_id, &execution.turn_id);
            let _ = app.emit("resources-changed", ());
            if let Ok(topic) = load_topic(&store, &execution.conversation_id) {
                crate::desktop::refresh_topic_title(&app, &topic);
            }
        }
    });
    tasks.insert(turn_id, (attempt_id, task.abort_handle()));
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn discussion_submit(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    id: String,
    topic_id: Option<String>,
    text: String,
    context: Vec<UiSource>,
    collection_id: Option<String>,
    origin: Option<UiOrigin>,
    quick: Option<bool>,
) -> HostResult<UiTopic> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let initial = topic_id.is_none();
    let topic_id = topic_id.unwrap_or_else(|| id.clone());
    let store = state.store();
    let topic = {
        let _tasks = state
            .tasks
            .lock()
            .map_err(|_| HostError::new("discussion_unavailable"))?;
        let (topic, _) = persist_discussion_input(
            &store,
            &id,
            &topic_id,
            &text,
            &context,
            collection_id.as_deref(),
            origin.as_ref(),
        )?;
        let draft_key = format!("discussion:{}", topic.id);
        if initial && store.state_db().read_draft(&draft_key)?.is_none() {
            let draft = UiDraft {
                context_export: None,
                key: draft_key.clone(),
                request_id: uuid::Uuid::new_v4().to_string(),
                title: String::new(),
                body: String::new(),
                expected_version: None,
                context: Some(context),
                origin,
                destination: None,
            };
            let payload = serde_json::to_string(&draft).map_err(|_| HostError::new("invalid"))?;
            store.state_db().save_draft(&draft_key, &payload)?;
        }
        topic
    };
    let is_quick = quick.unwrap_or(false);
    if is_quick && let Err(error) = crate::desktop::remember_topic(&app, &topic).await {
        let tasks = state
            .tasks
            .lock()
            .map_err(|_| HostError::new("discussion_unavailable"))?;
        let execution = fail_unlaunched_input(&store, &tasks, &id, error.code)?;
        emit_discussion_ids(&app, &execution.conversation_id, &execution.turn_id);
        let _ = app.emit("resources-changed", ());
        return Err(error);
    }
    let mut tasks = state
        .tasks
        .lock()
        .map_err(|_| HostError::new("discussion_unavailable"))?;
    let execution = wiki_agent::turn_execution(&store, &id)?;
    launch_discussion(app.clone(), &state, execution, is_quick, &mut tasks)?;
    let _ = app.emit("resources-changed", ());
    Ok(topic)
}

#[tauri::command]
async fn discussion_retry(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    input_id: String,
) -> HostResult<UiTopic> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    let mut tasks = state
        .tasks
        .lock()
        .map_err(|_| HostError::new("discussion_unavailable"))?;
    if let Some((_, task)) = tasks.remove(&input_id) {
        task.abort();
    }
    let attempt = uuid::Uuid::new_v4().to_string();
    let execution = wiki_agent::retry_turn(&store, &input_id, &attempt)?;
    let topic = load_topic(&store, &execution.conversation_id)?;
    if is_lint_turn(&execution) {
        launch_lint(
            app.clone(),
            &state,
            execution,
            topic.collection_id.clone(),
            &mut tasks,
        )?;
    } else {
        launch_discussion(
            app.clone(),
            &state,
            execution,
            window.label() == "capture",
            &mut tasks,
        )?;
    }
    let _ = app.emit("resources-changed", ());
    Ok(topic)
}

#[tauri::command]
async fn discussion_cancel(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    id: String,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    let mut tasks = state
        .tasks
        .lock()
        .map_err(|_| HostError::new("discussion_unavailable"))?;
    let execution = wiki_agent::turn_execution(&store, &id)?;
    if execution.state == "processing" {
        wiki_agent::cancel_turn(&store, &id)?;
    }
    if let Some((_, task)) = tasks.remove(&id) {
        task.abort();
    }
    emit_discussion_ids(&app, &execution.conversation_id, &execution.turn_id);
    let _ = app.emit("resources-changed", ());
    Ok(())
}

#[tauri::command]
async fn discussion_messages(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    id: String,
    before: Option<i64>,
) -> HostResult<Vec<UiMessage>> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || {
        let mut all = wiki_agent::conversation_messages_rich(&store, &id)?;
        if let Some(seq_before) = before {
            all.retain(|m| m.seq < seq_before);
        }
        let len = all.len();
        let slice = if len > 40 {
            all.split_off(len - 40)
        } else {
            all
        };
        Ok(slice
            .into_iter()
            .map(|m| UiMessage {
                seq: m.seq,
                id: m.id,
                text: m.text,
                role: m.role,
                turn_id: m.turn_id,
                status: m.status,
                error_code: m.error_code,
                progress: m.progress,
                followups: m.followups,
                receipts: m
                    .receipts
                    .iter()
                    .map(|r| map_op_receipt(&store, r))
                    .collect(),
                citations: m
                    .citations
                    .into_iter()
                    .map(|c| UiMessageCitation {
                        source: UiSource {
                            kind: match c.kind {
                                RecordKind::Wiki => "wiki".into(),
                                RecordKind::Raw => "raw".into(),
                            },
                            id: c.target_id,
                            rel_path: c.rel_path,
                        },
                        available: c.available,
                    })
                    .collect(),
                lint_findings: m.lint_findings,
                lint_has_more: m.lint_has_more,
            })
            .collect())
    })
    .await
}

fn resolve_discussion_source(
    store: &VaultStore,
    source: UiSource,
    message_id: Option<&str>,
) -> memivy_core::vault::Result<UiSourceEvidence> {
    let core_kind = match source.kind.as_str() {
        "raw" | "capture" => RecordKind::Raw,
        "wiki" | "version" => RecordKind::Wiki,
        _ => return Err(VaultError::Invalid),
    };
    if let Some(mid) = message_id {
        if let Ok(ev) = wiki_agent::resolve_citation_evidence(store, mid, core_kind, &source.id) {
            return Ok(UiSourceEvidence {
                source: UiSource {
                    kind: match ev.kind {
                        RecordKind::Wiki => "wiki".into(),
                        RecordKind::Raw => "raw".into(),
                    },
                    id: ev.target_id,
                    rel_path: Some(ev.rel_path),
                },
                title: ev.title,
                text: ev.text,
                truncated: ev.truncated,
                recorded_at: ev.recorded_at,
                current: ev.current,
                edited_since_cited: ev.edited_since_cited,
                start: ev.start,
            });
        }
        if source.kind == "version"
            && let Ok(ev) =
                wiki_agent::resolve_citation_evidence(store, mid, RecordKind::Raw, &source.id)
        {
            return Ok(UiSourceEvidence {
                source: UiSource {
                    kind: "raw".into(),
                    id: ev.target_id,
                    rel_path: Some(ev.rel_path),
                },
                title: ev.title,
                text: ev.text,
                truncated: ev.truncated,
                recorded_at: ev.recorded_at,
                current: ev.current,
                edited_since_cited: ev.edited_since_cited,
                start: ev.start,
            });
        }
    }
    let raw_to_evidence = |detail: RawNoteDetail, kind: String, id: String| {
        let title = detail
            .frontmatter
            .title
            .clone()
            .or(detail.frontmatter.file_name.clone())
            .unwrap_or_else(|| detail.record_key.id.clone());
        UiSourceEvidence {
            source: UiSource {
                kind,
                id,
                rel_path: Some(detail.record_key.rel_path),
            },
            title,
            text: detail.body,
            truncated: false,
            recorded_at: detail.created_at,
            current: true,
            edited_since_cited: false,
            start: 0,
        }
    };
    match core_kind {
        RecordKind::Wiki => {
            if let Some(detail) = source
                .rel_path
                .as_deref()
                .and_then(|rp| store.read_wiki(rp).ok())
                .or_else(|| store.read_wiki_by_id(&source.id).ok())
                .or_else(|| find_wiki_by_sha256(store, &source.id).ok().flatten())
                .or_else(|| store.read_wiki(&source.id).ok())
            {
                return Ok(UiSourceEvidence {
                    source: UiSource {
                        kind: source.kind,
                        id: source.id,
                        rel_path: Some(detail.record_key.rel_path),
                    },
                    title: detail.title,
                    text: detail.body,
                    truncated: false,
                    recorded_at: detail.updated_at,
                    current: true,
                    edited_since_cited: false,
                    start: 0,
                });
            }
            // Imported raw files opened via "Organize with AI" pass `{ kind: "version", id: sha256 }`.
            if source.kind == "version"
                && let Some(raw) = resolve_raw_by_ui_source(store, &source)
            {
                return Ok(raw_to_evidence(raw, source.kind, source.id));
            }
            Err(VaultError::Unavailable)
        }
        RecordKind::Raw => {
            let detail = resolve_raw_by_ui_source(store, &source).ok_or(VaultError::Unavailable)?;
            let id = detail.record_key.id.clone();
            Ok(raw_to_evidence(detail, "raw".into(), id))
        }
    }
}

#[tauri::command]
async fn discussion_source(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    source: UiSource,
    message_id: Option<String>,
) -> HostResult<UiSourceEvidence> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || resolve_discussion_source(&store, source, message_id.as_deref())).await
}

fn persist_discussion_save_text(
    store: &VaultStore,
    id: String,
    input_id: String,
    text: String,
    title: String,
    destination: UiDestination,
) -> memivy_core::vault::Result<UiReceipt> {
    if text.trim().is_empty() || title.trim().is_empty() {
        return Err(VaultError::Invalid);
    }
    // Pre-validate Existing target CAS & active draft BEFORE archiving an immutable `raw/` note,
    // so a stale version or open editor draft never leaves an orphaned pending raw file on disk.
    let existing_target = match &destination {
        UiDestination::New => None,
        UiDestination::Existing {
            memory_id,
            expected_version,
        } => {
            let target = store
                .read_wiki_by_id(memory_id)
                .or_else(|_| store.read_wiki(memory_id))?;
            if target.content_sha256 != *expected_version {
                return Err(VaultError::Conflict);
            }
            if store.state_db().has_conflicting_draft(
                &target.record_key.rel_path,
                Some(&target.record_key.id),
                None,
            )? {
                return Err(VaultError::Conflict);
            }
            Some((target.record_key.rel_path, expected_version.clone()))
        }
    };

    // Archive saved text to `raw/` first for immutable provenance.
    let cap = store.capture_raw(&CaptureRawRequest {
        request_id: Some(id.clone()),
        text: text.clone(),
        origin: RawOrigin::Discussion,
        source_app: "Memivy".into(),
        authorship: Authorship::User,
        project: None,
        session_uri: Some(format!("memivy://discussion/turn/{input_id}")),
        file_name: None,
        title: Some(title.clone()),
        context: None,
    })?;
    let op = match existing_target {
        None => WikiMutationOp::Create {
            slug_hint: None,
            title: title.clone(),
            summary: String::new(),
            collections: Vec::new(),
            pinned: false,
            sources: vec![cap.rel_path.clone()],
            body: text,
        },
        Some((rel_path, expected_sha256)) => WikiMutationOp::Append {
            rel_path,
            expected_sha256,
            append_markdown: text,
            new_summary: None,
            add_sources: vec![cap.rel_path.clone()],
        },
    };
    let rec = store.apply_ops(&CommitOpsRequest {
        request_id: id,
        batch_id: None,
        turn_id: Some(input_id.clone()),
        actor: OpActor::User,
        action: OpAction::Discussion,
        summary: format!("Saved '{title}'"),
        raw_ids: vec![cap.raw_id],
        consume_draft_key: None,
        ops: vec![op],
    })?;
    if let Ok(exec) = wiki_agent::turn_execution(store, &input_id) {
        let _ = store
            .cache_db()
            .emit_ui_change("discussion", &exec.conversation_id, false);
    }
    Ok(map_op_receipt(store, &rec))
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn discussion_save_text(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    id: String,
    input_id: String,
    text: String,
    title: String,
    destination: UiDestination,
) -> HostResult<UiReceipt> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    let receipt = blocking(move || {
        persist_discussion_save_text(&store, id, input_id, text, title, destination)
    })
    .await?;
    let _ = app.emit("resources-changed", ());
    Ok(receipt)
}

#[tauri::command]
async fn discussion_changes(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    input_id: String,
) -> HostResult<Vec<UiChangeEntry>> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || {
        let turn_ops = store.turn_receipts(&input_id)?;
        let ops = if !turn_ops.is_empty() {
            turn_ops
        } else if let Some(single) = store.op_receipt(&input_id)? {
            vec![single]
        } else if let Some((by_req, _)) = store.state_db().read_op_by_request_id(&input_id)? {
            vec![by_req]
        } else {
            Vec::new()
        };
        let mut entries = Vec::new();
        for op in ops {
            for ch in store.op_changes(&op.op_id)? {
                entries.push(map_change_entry(ch));
            }
        }
        Ok(entries)
    })
    .await
}

fn emit_undo_discussion_change(store: &VaultStore, op: &OpReceipt) -> Option<(String, String)> {
    let tid = op.turn_id.as_deref()?;
    if let Ok(exec) = wiki_agent::turn_execution(store, tid) {
        let _ = store
            .cache_db()
            .emit_ui_change("discussion", &exec.conversation_id, false);
        Some((exec.conversation_id, tid.to_owned()))
    } else {
        let _ = store.cache_db().emit_ui_change("discussion", "*", false);
        None
    }
}

fn perform_discussion_undo(
    store: &VaultStore,
    input_id: &str,
) -> memivy_core::vault::Result<(UiAgentUndoResult, Vec<(String, String)>)> {
    let turn_ops = store.turn_receipts(input_id)?;
    let ops: Vec<OpReceipt> = if !turn_ops.is_empty() {
        turn_ops
    } else if let Some(single) = store.op_receipt(input_id)? {
        vec![single]
    } else if let Some((by_req, _)) = store.state_db().read_op_by_request_id(input_id)? {
        vec![by_req]
    } else {
        return Err(VaultError::Unavailable);
    };
    let applied: Vec<OpReceipt> = ops
        .into_iter()
        .filter(|o| o.status == OpStatus::Applied)
        .collect();
    if applied.is_empty() {
        return Ok((
            UiAgentUndoResult {
                receipt: None,
                conflicts: Vec::new(),
            },
            Vec::new(),
        ));
    }
    let mut last_receipt = None;
    let mut all_conflicts = Vec::new();
    let mut touched_turns: Vec<(String, String)> = Vec::new();
    let mut any_undone = false;
    for op in applied.into_iter().rev() {
        let res = store.undo_op(&op.op_id)?;
        if !res.conflicts.is_empty() {
            all_conflicts.extend(res.conflicts.into_iter().map(map_undo_conflict));
            break;
        }
        any_undone = true;
        if let Some(pair) = emit_undo_discussion_change(store, &op)
            && !touched_turns.contains(&pair)
        {
            touched_turns.push(pair);
        }
        if let Some(rec) = res.receipt {
            last_receipt = Some(map_op_receipt(store, &rec));
        }
    }
    if any_undone && touched_turns.is_empty() {
        if let Ok(exec) = wiki_agent::turn_execution(store, input_id) {
            let _ = store
                .cache_db()
                .emit_ui_change("discussion", &exec.conversation_id, false);
            touched_turns.push((exec.conversation_id, exec.turn_id));
        } else {
            let _ = store.cache_db().emit_ui_change("discussion", "*", false);
        }
    }
    Ok((
        UiAgentUndoResult {
            receipt: last_receipt,
            conflicts: all_conflicts,
        },
        touched_turns,
    ))
}

#[tauri::command]
async fn discussion_undo(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    input_id: String,
    request_id: String,
) -> HostResult<UiAgentUndoResult> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let _ = request_id;
    let store = state.store();
    let (result, touched_turns) =
        blocking(move || perform_discussion_undo(&store, &input_id)).await?;
    for (conv_id, turn_id) in touched_turns {
        emit_discussion_ids(&app, &conv_id, &turn_id);
    }
    let _ = app.emit("resources-changed", ());
    Ok(result)
}

#[tauri::command]
async fn library_agent_changes(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    memory_id: String,
) -> HostResult<Vec<UiAgentChangeGroup>> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || {
        let key = UiRecordKey::memory(memory_id, None);
        let Ok(rel_path) = resolve_wiki_rel_path_by_ui_key(&store, &key) else {
            return Ok(Vec::new());
        };
        let ops = store.page_history(&rel_path, 30)?;
        let mut groups: Vec<UiAgentChangeGroup> = Vec::new();
        for op in ops {
            if op.actor != OpActor::Ai {
                continue;
            }
            let group_id = op.turn_id.clone().unwrap_or_else(|| op.op_id.clone());
            let mapped = map_op_receipt(&store, &op);
            if let Some(existing) = groups.iter_mut().find(|g| g.input_id == group_id) {
                existing.receipts.push(mapped);
            } else {
                groups.push(UiAgentChangeGroup {
                    input_id: group_id,
                    receipts: vec![mapped],
                });
            }
        }
        Ok(groups)
    })
    .await
}

#[tauri::command]
async fn memory_receipts(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    key: UiRecordKey,
) -> HostResult<Vec<UiMemoryReceipt>> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || {
        let Ok(rel_path) = resolve_wiki_rel_path_by_ui_key(&store, &key) else {
            return Ok(Vec::new());
        };
        let ops = store.page_history(&rel_path, 30)?;
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            if op.action == OpAction::Undo
                || op.request_id.starts_with("legacy-ver-")
                || (op.actor != OpActor::Ai && op.action != OpAction::Import)
            {
                continue;
            }
            let changes = store.op_changes(&op.op_id).unwrap_or_default();
            let record_after = changes
                .iter()
                .find(|c| c.rel_path == rel_path)
                .and_then(|c| c.after_sha256.clone());
            let logical_input_id = if op.actor == OpActor::Ai {
                Some(op.turn_id.clone().unwrap_or_else(|| op.op_id.clone()))
            } else {
                op.turn_id.clone()
            };
            let mut receipt = map_op_receipt(&store, &op);
            if op.action == OpAction::Import {
                receipt.summary = None;
            }
            out.push(UiMemoryReceipt {
                receipt,
                logical_input_id,
                record_after_version: record_after,
            });
        }
        Ok(out)
    })
    .await
}

#[tauri::command]
async fn memory_receipt_changes(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    request: String,
) -> HostResult<Vec<UiChangeEntry>> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || {
        let op = match store.state_db().read_op_by_request_id(&request)? {
            Some((op, _)) => op,
            None => store.op_receipt(&request)?.ok_or(VaultError::Unavailable)?,
        };
        let changes = store.op_changes(&op.op_id)?;
        Ok(changes.into_iter().map(map_change_entry).collect())
    })
    .await
}

// =============================================================================
// Navigation & Collections Commands
// =============================================================================

#[tauri::command]
async fn navigation_collections(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<Vec<UiCollection>> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || {
        let cols = store.list_collections()?;
        Ok(cols
            .into_iter()
            .map(|c| UiCollection {
                id: c.id,
                name: c.name,
                description: c.description,
                revision: 1,
                count: c.count,
                source: c.source,
            })
            .collect())
    })
    .await
}

#[tauri::command]
async fn navigation_record(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    key: UiRecordKey,
) -> HostResult<UiRecordNavigation> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || match resolve_wiki_by_ui_key(&store, &key) {
        Ok(detail) => Ok(UiRecordNavigation {
            pinned: detail.pinned,
            collections: detail.collections,
        }),
        Err(VaultError::Unavailable) => Ok(UiRecordNavigation {
            pinned: false,
            collections: Vec::new(),
        }),
        Err(e) => Err(e),
    })
    .await
}

#[tauri::command]
async fn navigation_pin(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    key: UiRecordKey,
    pinned: bool,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || {
        let detail = resolve_wiki_by_ui_key(&store, &key)?;
        store.apply_ops(&CommitOpsRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: if pinned {
                format!("Pinned '{}'", detail.title)
            } else {
                format!("Unpinned '{}'", detail.title)
            },
            raw_ids: Vec::new(),
            consume_draft_key: None,
            ops: vec![WikiMutationOp::UpdateMeta {
                rel_path: detail.record_key.rel_path,
                expected_sha256: detail.content_sha256,
                title: None,
                summary: None,
                collections: None,
                pinned: Some(pinned),
            }],
        })?;
        Ok(())
    })
    .await?;
    let _ = app.emit("resources-changed", ());
    Ok(())
}

#[tauri::command]
async fn navigation_collect(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    key: UiRecordKey,
    collection: String,
    included: bool,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || {
        let detail = resolve_wiki_by_ui_key(&store, &key)?;
        let mut next_cols = detail.collections;
        if included {
            if !next_cols.contains(&collection) {
                next_cols.push(collection);
            }
        } else {
            next_cols.retain(|c| c != &collection);
        }
        store.apply_ops(&CommitOpsRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: format!("Updated collections on '{}'", detail.title),
            raw_ids: Vec::new(),
            consume_draft_key: None,
            ops: vec![WikiMutationOp::UpdateMeta {
                rel_path: detail.record_key.rel_path,
                expected_sha256: detail.content_sha256,
                title: None,
                summary: None,
                collections: Some(next_cols),
                pinned: None,
            }],
        })?;
        Ok(())
    })
    .await?;
    let _ = app.emit("resources-changed", ());
    Ok(())
}

#[tauri::command]
async fn navigation_save_collection(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    id: String,
    name: String,
    description: String,
    expected: Option<i64>,
) -> HostResult<String> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    let saved_id = blocking(move || {
        let existing_id = expected.map(|_| id.as_str());
        let meta = store.save_collection(existing_id, &name, &description)?;
        Ok(meta.id)
    })
    .await?;
    let _ = app.emit("resources-changed", ());
    Ok(saved_id)
}

#[tauri::command]
async fn navigation_archive_collection(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    id: String,
    archived: bool,
    expected: i64,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let _ = expected;
    let store = state.store();
    blocking(move || {
        if archived {
            store.delete_collection(&id)?;
        }
        Ok(())
    })
    .await?;
    let _ = app.emit("resources-changed", ());
    Ok(())
}

// =============================================================================
// Library Query, Detail, Edit, Action, Activity, Drafts
// =============================================================================

#[tauri::command]
async fn library_changes(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    cursor: Option<ChangeCursor>,
) -> HostResult<UiLibraryChanges> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || {
        let raw = store.library_changes(cursor.as_ref())?;
        let mut mapped = Vec::new();
        for ch in raw.changes {
            match ch.domain.as_str() {
                "wiki" => {
                    let entity = if ch.entity == "*" {
                        Some("*".into())
                    } else if let Ok(detail) = store.read_wiki(&ch.entity) {
                        Some(format!("memory:{}", detail.record_key.id))
                    } else {
                        Some("*".into())
                    };
                    mapped.push(UiDependency {
                        domain: "memory".into(),
                        entity: entity.clone(),
                    });
                    mapped.push(UiDependency {
                        domain: "navigation".into(),
                        entity,
                    });
                    mapped.push(UiDependency {
                        domain: "search".into(),
                        entity: Some("*".into()),
                    });
                }
                "inbox" => {
                    mapped.push(UiDependency {
                        domain: "raw".into(),
                        entity: Some("*".into()),
                    });
                    mapped.push(UiDependency {
                        domain: "vault".into(),
                        entity: Some("*".into()),
                    });
                }
                "trash" => {
                    mapped.push(UiDependency {
                        domain: "memory".into(),
                        entity: Some("*".into()),
                    });
                    mapped.push(UiDependency {
                        domain: "raw".into(),
                        entity: Some("*".into()),
                    });
                    mapped.push(UiDependency {
                        domain: "vault".into(),
                        entity: Some("*".into()),
                    });
                }
                "collection" => {
                    mapped.push(UiDependency {
                        domain: "collection".into(),
                        entity: Some(ch.entity),
                    });
                    mapped.push(UiDependency {
                        domain: "navigation".into(),
                        entity: Some("*".into()),
                    });
                }
                "discussion" => {
                    mapped.push(UiDependency {
                        domain: "discussion".into(),
                        entity: Some(ch.entity),
                    });
                }
                "vault" => {
                    mapped.push(UiDependency {
                        domain: "vault".into(),
                        entity: Some("*".into()),
                    });
                }
                other => {
                    mapped.push(UiDependency {
                        domain: other.to_owned(),
                        entity: Some(ch.entity),
                    });
                }
            }
        }
        Ok(UiLibraryChanges {
            cursor: raw.cursor,
            reset: raw.reset,
            changes: mapped,
        })
    })
    .await
}

#[tauri::command]
async fn library_query(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    query: UiLibraryQuery,
) -> HostResult<UiPage> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || {
        let offset = query.offset.unwrap_or(0);
        let limit = query.limit.unwrap_or(40).clamp(1, 100);
        let q_trim = query.query.trim();

        if query.trash {
            let mut items = store.list_trash()?;
            if !q_trim.is_empty() {
                let needle = q_trim.to_lowercase();
                items.retain(|t| {
                    t.title.to_lowercase().contains(&needle)
                        || t.snippet.to_lowercase().contains(&needle)
                });
            }
            if query.oldest == Some(true) {
                items.reverse();
            }
            let total = items.len();
            let page: Vec<UiRow> = items
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|t| {
                    let (key, kind_str) = match t.kind {
                        RecordKind::Wiki => (
                            UiRecordKey::memory(t.id.clone(), Some(t.original_rel_path.clone())),
                            "wiki",
                        ),
                        RecordKind::Raw => (
                            UiRecordKey::raw(t.id.clone(), Some(t.original_rel_path.clone())),
                            "raw",
                        ),
                    };
                    UiRow {
                        key,
                        title: t.title,
                        snippet: t.snippet,
                        updated_at: t.trashed_at,
                        origin: None,
                        rel_path: Some(t.original_rel_path),
                        record_kind: Some(kind_str),
                    }
                })
                .collect();
            let next_offset = (offset + page.len() < total).then_some(offset + page.len());
            return Ok(UiPage {
                items: page,
                next_offset,
                degraded_reason: None,
            });
        }

        let has_extra_filters = query.origin.is_some()
            || query.project.is_some()
            || query.since.is_some()
            || query.until.is_some()
            || query.exclude_collection_id.is_some();

        if !q_trim.is_empty() {
            let found = store.search_fts(&FtsSearchRequest {
                queries: vec![q_trim.to_owned()],
                scope: SearchScopeKind::Wiki,
                collection_id: query.collection_id.clone(),
                origin: query.origin.as_deref().and_then(RawOrigin::parse),
                project: query.project.clone(),
                since: query.since,
                until: query.until,
                pinned: query.pinned.unwrap_or(false),
                limit: if has_extra_filters { 100 } else { limit },
                offset: if has_extra_filters { 0 } else { offset },
                excerpt_chars: 180,
            })?;
            let mut rows = Vec::new();
            for hit in found.items {
                if let Some(ref ex) = query.exclude_collection_id
                    && hit.collections.iter().any(|c| c == ex)
                {
                    continue;
                }
                let origin = store
                    .read_wiki(&hit.record_key.rel_path)
                    .ok()
                    .and_then(|d| first_source_origin(&store, &d));
                rows.push(UiRow {
                    key: UiRecordKey::memory(
                        hit.record_key.id,
                        Some(hit.record_key.rel_path.clone()),
                    ),
                    title: hit.title,
                    snippet: hit.snippet,
                    updated_at: hit.updated_at,
                    origin,
                    rel_path: Some(hit.record_key.rel_path),
                    record_kind: Some("wiki"),
                });
            }
            if has_extra_filters {
                let total = rows.len();
                let page: Vec<_> = rows.into_iter().skip(offset).take(limit).collect();
                let next_offset = (offset + page.len() < total).then_some(offset + page.len());
                return Ok(UiPage {
                    items: page,
                    next_offset,
                    degraded_reason: None,
                });
            }
            return Ok(UiPage {
                items: rows,
                next_offset: found.next_offset,
                degraded_reason: None,
            });
        }

        let listed = store.list_wiki(&WikiListQuery {
            query: None,
            collection_id: query.collection_id.clone(),
            pinned: query.pinned.unwrap_or(false),
            oldest: query.oldest.unwrap_or(false),
            offset: if has_extra_filters { 0 } else { offset },
            limit: if has_extra_filters { 500 } else { limit },
        })?;
        let mut rows = Vec::new();
        for item in listed.items {
            let detail = store.read_wiki(&item.record_key.rel_path).ok();
            if has_extra_filters {
                let Some(ref d) = detail else {
                    continue;
                };
                if !wiki_page_matches_filters(
                    &store,
                    d,
                    query.origin.as_deref(),
                    query.project.as_deref(),
                    query.since,
                    query.until,
                    query.exclude_collection_id.as_deref(),
                ) {
                    continue;
                }
            }
            let origin = detail.as_ref().and_then(|d| first_source_origin(&store, d));
            rows.push(UiRow {
                key: UiRecordKey::memory(
                    item.record_key.id,
                    Some(item.record_key.rel_path.clone()),
                ),
                title: item.title,
                snippet: if item.summary.is_empty() {
                    item.snippet
                } else {
                    item.summary
                },
                updated_at: item.updated_at,
                origin,
                rel_path: Some(item.record_key.rel_path),
                record_kind: Some("wiki"),
            });
        }
        if has_extra_filters {
            let total = rows.len();
            let page: Vec<_> = rows.into_iter().skip(offset).take(limit).collect();
            let next_offset = (offset + page.len() < total).then_some(offset + page.len());
            Ok(UiPage {
                items: page,
                next_offset,
                degraded_reason: None,
            })
        } else {
            Ok(UiPage {
                items: rows,
                next_offset: listed.next_offset,
                degraded_reason: None,
            })
        }
    })
    .await
}

#[tauri::command]
async fn activity_summary(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<UiActivitySummary> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || {
        let info = store.vault_info(None)?;
        let days = store
            .activity_by_day(None, None)?
            .into_iter()
            .map(|d| UiActivityDay {
                date: d.day,
                count: d.raw_count,
            })
            .collect();
        Ok(UiActivitySummary {
            memory_count: info.wiki_count,
            days,
        })
    })
    .await
}

#[tauri::command]
async fn activity_records(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    since: i64,
    until: i64,
    offset: usize,
) -> HostResult<UiActivityRecords> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || {
        let all = store.list_raw(&RawListQuery {
            limit: 500,
            ..Default::default()
        })?;
        let filtered: Vec<_> = all
            .items
            .into_iter()
            .filter(|r| r.created_at >= since && r.created_at < until)
            .collect();
        let total = filtered.len();
        let page: Vec<UiActivityRow> = filtered
            .into_iter()
            .skip(offset)
            .take(40)
            .map(|r| {
                let compiled = r
                    .compiled_wiki_paths
                    .first()
                    .and_then(|p| store.read_wiki(p).ok());
                let (key, title, rel_path, record_kind) = match compiled {
                    Some(page) => (
                        UiRecordKey::memory(
                            page.record_key.id,
                            Some(page.record_key.rel_path.clone()),
                        ),
                        page.title,
                        page.record_key.rel_path,
                        "wiki",
                    ),
                    None => (
                        UiRecordKey::memory(r.raw_id.clone(), Some(r.record_key.rel_path.clone())),
                        r.title.clone().unwrap_or_else(|| r.snippet.clone()),
                        r.record_key.rel_path.clone(),
                        "raw",
                    ),
                };
                UiActivityRow {
                    id: r.raw_id,
                    row: UiRow {
                        key,
                        title,
                        snippet: r.snippet,
                        updated_at: r.created_at,
                        origin: Some(raw_origin_to_ui(
                            r.origin,
                            &r.source_app,
                            r.authorship,
                            r.project.as_deref(),
                            None,
                            r.file_name.as_deref(),
                        )),
                        rel_path: Some(rel_path),
                        record_kind: Some(record_kind),
                    },
                }
            })
            .collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        Ok(UiActivityRecords {
            items: page,
            next_offset,
        })
    })
    .await
}

#[tauri::command]
async fn library_detail(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    key: UiRecordKey,
    archives: Option<bool>,
) -> HostResult<UiDetail> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    let include_archives = archives.unwrap_or(true);
    blocking(move || {
        if key.kind == "raw" {
            if let Ok(raw) = store.read_raw(&key.id) {
                return Ok(build_raw_as_detail(raw));
            }
            if let Ok(item) = find_trash_item(&store, &key) {
                return build_trashed_detail(&store, &item);
            }
            return Err(VaultError::Unavailable);
        }

        // Active wiki page (including cold iCloud evicted placeholder handling).
        match resolve_wiki_by_ui_key(&store, &key) {
            Ok(detail) => return Ok(build_wiki_detail(&store, detail, include_archives)),
            Err(VaultError::CloudFileUnavailable) => {
                if let Ok(rel) = resolve_wiki_rel_path_by_ui_key(&store, &key)
                    && let Ok(Some(mut cached)) = store.cache_db().read_wiki_detail(&rel)
                {
                    cached.evicted_in_icloud = true;
                    return Ok(build_wiki_detail(&store, cached, false));
                }
                return Err(VaultError::CloudFileUnavailable);
            }
            Err(VaultError::Unavailable) => {}
            Err(e) => return Err(e),
        }

        // Fallback 1: Trashed wiki/raw item.
        if let Ok(item) = find_trash_item(&store, &key) {
            return build_trashed_detail(&store, &item);
        }

        // Fallback 2: Uncompiled imported/raw note opened via `{ kind: "memory", id: raw_id }`.
        if let Ok(raw) = store.read_raw(&key.id) {
            return Ok(build_raw_as_detail(raw));
        }

        Err(VaultError::Unavailable)
    })
    .await
}

#[tauri::command]
async fn library_projects(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<Vec<String>> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || {
        let mut projects = std::collections::BTreeSet::new();
        let mut offset = 0usize;
        loop {
            let page = store.list_raw(&RawListQuery {
                offset,
                limit: 200,
                ..Default::default()
            })?;
            for item in page.items {
                if let Some(project) = item.project {
                    let trimmed = project.trim();
                    if !trimmed.is_empty() {
                        projects.insert(trimmed.to_owned());
                    }
                }
            }
            if projects.len() >= 200 {
                break;
            }
            match page.next_offset {
                Some(next) if next > offset => offset = next,
                _ => break,
            }
        }
        Ok(projects.into_iter().take(200).collect())
    })
    .await
}

#[tauri::command]
async fn library_topics(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<Vec<UiTopic>> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    blocking(move || {
        Ok(store
            .state_db()
            .list_conversations(20)?
            .into_iter()
            .map(UiTopic::from)
            .collect())
    })
    .await
}

#[tauri::command]
async fn draft_read(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    key: String,
) -> HostResult<Option<UiDraft>> {
    require(&window)?;
    let store = state.store();
    blocking(move || {
        let Some(stored) = store.state_db().read_draft(&key)? else {
            return Ok(None);
        };
        let draft: UiDraft =
            serde_json::from_str(&stored.payload).map_err(|_| VaultError::Integrity)?;
        Ok(Some(draft))
    })
    .await
}

#[tauri::command]
async fn draft_write(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    draft: UiDraft,
    expected_request: Option<String>,
) -> HostResult<bool> {
    require(&window)?;
    let store = state.store();
    let changed_key = draft.key.clone();
    let written = blocking(move || {
        let current = store.state_db().read_draft(&draft.key)?;
        let current_req = current
            .as_ref()
            .and_then(|s| serde_json::from_str::<UiDraft>(&s.payload).ok())
            .map(|d| d.request_id);
        if current_req.as_deref() != expected_request.as_deref() {
            return Ok(false);
        }
        let payload = serde_json::to_string(&draft).map_err(|_| VaultError::Invalid)?;
        store.state_db().save_draft(&draft.key, &payload)?;
        Ok(true)
    })
    .await?;
    if written {
        let _ = app.emit_to(
            if window.label() == "main" {
                "capture"
            } else {
                "main"
            },
            "draft-changed",
            &changed_key,
        );
    }
    Ok(written)
}

#[tauri::command]
async fn draft_clear(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    key: String,
    request: String,
) -> HostResult<bool> {
    require(&window)?;
    let store = state.store();
    let changed_key = key.clone();
    let cleared = blocking(move || {
        let current = store.state_db().read_draft(&key)?;
        let matches = current
            .as_ref()
            .and_then(|s| serde_json::from_str::<UiDraft>(&s.payload).ok())
            .is_some_and(|d| d.request_id == request);
        if !matches {
            return Ok(false);
        }
        store.state_db().clear_draft(&key)?;
        Ok(true)
    })
    .await?;
    if cleared {
        let _ = app.emit_to(
            if window.label() == "main" {
                "capture"
            } else {
                "main"
            },
            "draft-changed",
            &changed_key,
        );
    }
    Ok(cleared)
}

#[tauri::command]
async fn library_edit(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    draft: UiDraft,
) -> HostResult<UiReceipt> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    let receipt = blocking(move || {
        let rec = match draft.expected_version {
            Some(expected_sha) => {
                let raw_id = draft
                    .key
                    .strip_prefix("memory:")
                    .or_else(|| draft.key.strip_prefix("wiki:"))
                    .unwrap_or(&draft.key);
                let detail = store
                    .read_wiki_by_id(raw_id)
                    .or_else(|_| store.read_wiki(raw_id))?;
                let summary = frontmatter::fallback_summary_from_body(&draft.body);
                store.edit_wiki_page(
                    &draft.request_id,
                    &detail.record_key.rel_path,
                    &expected_sha,
                    &draft.title,
                    &summary,
                    detail.collections,
                    detail.pinned,
                    &draft.body,
                    Some(draft.key),
                )?
            }
            None => {
                // `missingOnDisk` recreate: file was removed externally while editing.
                let summary = frontmatter::fallback_summary_from_body(&draft.body);
                store.apply_ops(&CommitOpsRequest {
                    request_id: draft.request_id,
                    batch_id: None,
                    turn_id: None,
                    actor: OpActor::User,
                    action: OpAction::Edit,
                    summary: format!("Recreated '{}'", draft.title),
                    raw_ids: Vec::new(),
                    consume_draft_key: Some(draft.key),
                    ops: vec![WikiMutationOp::Create {
                        slug_hint: None,
                        title: draft.title,
                        summary,
                        collections: Vec::new(),
                        pinned: false,
                        sources: Vec::new(),
                        body: draft.body,
                    }],
                })?
            }
        };
        Ok(map_op_receipt(&store, &rec))
    })
    .await?;
    let _ = app.emit("resources-changed", ());
    Ok(receipt)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Trash {
        key: UiRecordKey,
        expected: Option<String>,
    },
    Restore {
        key: UiRecordKey,
        #[serde(default)]
        #[allow(dead_code)]
        revision: Option<i64>,
    },
    UndoTrash {
        key: UiRecordKey,
        #[allow(dead_code)]
        version: String,
        #[allow(dead_code)]
        revision: i64,
    },
    Purge {
        key: UiRecordKey,
    },
    EmptyTrash,
    RestoreArchive {
        request_id: String,
        memory_id: String,
        expected: String,
        capture_id: String,
    },
    RestoreVersion {
        request_id: String,
        memory_id: String,
        expected: String,
        version_id: String,
    },
    Undo {
        request_id: String,
        original_request: String,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum LibraryActionResult {
    Receipt(Box<UiReceipt>),
    Trash { revision: i64 },
}

#[tauri::command]
async fn library_action(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    action: Action,
) -> HostResult<Option<LibraryActionResult>> {
    let _update_work = crate::updates::work()?;
    require(&window)?;
    let store = state.store();
    let (result, undone_turn) = blocking(move || {
        match action {
            Action::Trash { key, expected } => {
                if key.kind == "raw" {
                    store.trash_raw(&key.id, true)?;
                } else {
                    let rel = resolve_wiki_rel_path_by_ui_key(&store, &key)?;
                    store.trash_wiki(&rel, expected.as_deref())?;
                }
                return Ok((Some(LibraryActionResult::Trash { revision: 1 }), None));
            }
            Action::Restore { key, revision: _ } => {
                let item = find_trash_item(&store, &key)?;
                store.restore_trash(&item.trash_name)?;
            }
            Action::UndoTrash {
                key,
                version: _,
                revision: _,
            } => {
                let item = find_trash_item(&store, &key)?;
                store.restore_trash(&item.trash_name)?;
            }
            Action::Purge { key } => {
                let item = find_trash_item(&store, &key)?;
                store.purge_trash_item(&item.trash_name)?;
            }
            Action::EmptyTrash => {
                store.empty_trash()?;
            }
            Action::RestoreArchive {
                request_id,
                memory_id,
                expected,
                capture_id,
            } => {
                let detail = store
                    .read_wiki_by_id(&memory_id)
                    .or_else(|_| store.read_wiki(&memory_id))?;
                let raw = store.read_raw(&capture_id)?;
                let summary = frontmatter::fallback_summary_from_body(&raw.body);
                let rec = store.edit_wiki_page(
                    &request_id,
                    &detail.record_key.rel_path,
                    &expected,
                    &detail.title,
                    &summary,
                    detail.collections,
                    detail.pinned,
                    &raw.body,
                    None,
                )?;
                return Ok((
                    Some(LibraryActionResult::Receipt(Box::new(map_op_receipt(
                        &store, &rec,
                    )))),
                    None,
                ));
            }
            Action::RestoreVersion {
                request_id,
                memory_id,
                expected,
                version_id,
            } => {
                let detail = store
                    .read_wiki_by_id(&memory_id)
                    .or_else(|_| store.read_wiki(&memory_id))?;
                let bytes = store
                    .blob_store()
                    .get(&version_id)?
                    .ok_or(VaultError::Unavailable)?;
                let text = String::from_utf8(bytes).map_err(|_| VaultError::Integrity)?;
                let parsed = frontmatter::parse_wiki_doc(
                    &detail.record_key.rel_path,
                    &text,
                    "1970-01-01T00:00:00Z",
                );
                let rec = store.edit_wiki_page(
                    &request_id,
                    &detail.record_key.rel_path,
                    &expected,
                    &parsed.frontmatter.title,
                    &parsed.frontmatter.summary,
                    parsed.frontmatter.collections,
                    parsed.frontmatter.pinned,
                    &parsed.body,
                    None,
                )?;
                return Ok((
                    Some(LibraryActionResult::Receipt(Box::new(map_op_receipt(
                        &store, &rec,
                    )))),
                    None,
                ));
            }
            Action::Undo {
                request_id,
                original_request,
            } => {
                if request_id.trim().is_empty() {
                    return Err(VaultError::Invalid);
                }
                let op = match store.state_db().read_op_by_request_id(&original_request)? {
                    Some((op, _)) => op,
                    None => store
                        .op_receipt(&original_request)?
                        .ok_or(VaultError::Unavailable)?,
                };
                let undo = store.undo_op(&op.op_id)?;
                if !undo.conflicts.is_empty() {
                    return Err(VaultError::Conflict);
                }
                let undone_turn = emit_undo_discussion_change(&store, &op);
                if let Some(rec) = undo.receipt {
                    return Ok((
                        Some(LibraryActionResult::Receipt(Box::new(map_op_receipt(
                            &store, &rec,
                        )))),
                        undone_turn,
                    ));
                }
                return Ok((None, undone_turn));
            }
        }
        Ok((None, None))
    })
    .await?;
    if let Some((conv_id, turn_id)) = undone_turn {
        emit_discussion_ids(&app, &conv_id, &turn_id);
    }
    let _ = app.emit("resources-changed", ());
    Ok(result)
}

#[tauri::command]
async fn library_rebuild(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || {
        store.rebuild_cache()?;
        store.regenerate_index_if_changed()?;
        Ok(())
    })
    .await?;
    let _ = app.emit("resources-changed", ());
    Ok(())
}

#[tauri::command]
async fn memory_related(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    memory_id: String,
    expected_version: String,
    collection_id: Option<String>,
) -> HostResult<Vec<UiRelated>> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let _ = expected_version;
    let store = state.store();
    blocking(move || {
        let Ok(detail) = store
            .read_wiki_by_id(&memory_id)
            .or_else(|_| store.read_wiki(&memory_id))
        else {
            return Ok(Vec::new());
        };
        let related = store.related_pages(&detail.record_key.rel_path, 8)?;
        let mut out = Vec::new();
        for item in related {
            let Ok(target) = store.read_wiki(&item.record_key.rel_path) else {
                continue;
            };
            if let Some(ref cid) = collection_id
                && !target.collections.iter().any(|c| c == cid)
            {
                continue;
            }
            out.push(UiRelated {
                memory_id: target.record_key.id.clone(),
                version_id: target.content_sha256.clone(),
                title: target.title,
                snippet: if target.summary.is_empty() {
                    item.summary
                } else {
                    target.summary
                },
                source: UiSource {
                    kind: "wiki".into(),
                    id: target.record_key.id,
                    rel_path: Some(target.record_key.rel_path),
                },
            });
            if out.len() >= 5 {
                break;
            }
        }
        Ok(out)
    })
    .await
}

#[derive(Serialize)]
struct Settings {
    configured: bool,
}

#[tauri::command]
fn workspace_settings(
    window: tauri::WebviewWindow,
    state: tauri::State<Workspace>,
) -> HostResult<Settings> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let settings = crate::models::load(&state)?;
    if settings.llm.is_some() {
        settings.llm_backend()?;
    }
    Ok(Settings {
        configured: settings.llm.is_some(),
    })
}

#[tauri::command]
fn workspace_close(window: tauri::WebviewWindow) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    if window.label() != "main" {
        return Err(HostError::new("main_window_required"));
    }
    window
        .hide()
        .map_err(|_| HostError::new("window_hide_failed"))
}

// =============================================================================
// Tauri Application Bootstrapping
// =============================================================================

pub fn run(context: tauri::Context<tauri::Wry>) {
    let identifier = context.config().identifier.clone();
    if let Err(error) = crate::storage::validate_runtime_identity(&identifier) {
        eprintln!("{error}");
        std::process::exit(1);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            eprintln!("Memivy could not select the library: HOME is unavailable.");
            std::process::exit(1);
        });
    let root = crate::storage::application_root(
        &identifier,
        &home,
        std::env::var_os("MEMIVY_DATA_DIR")
            .map(PathBuf::from)
            .as_deref(),
    )
    .unwrap_or_else(|error: String| {
        eprintln!("Memivy could not select the library: {error}");
        std::process::exit(1);
    });
    let is_dev = identifier == crate::storage::DEVELOPMENT_IDENTIFIER;
    // Verify configured Vault path isolation before opening (Dev may never open Prod Vault).
    if is_dev
        && let Ok(Some(cfg)) = VaultConfig::read(&root)
        && let Err(error) =
            crate::storage::ensure_vault_isolation(&identifier, &home, &cfg.vault_path)
    {
        eprintln!("Memivy Dev could not open the Vault: {error}");
        std::process::exit(1);
    }

    let version = context.package_info().version.to_string();
    let builder = tauri::Builder::default().manage(crate::updates::Updates::new(
        version,
        root.join("updates.json"),
    ));
    let builder = if !cfg!(debug_assertions) && identifier == "com.memivy.app" {
        builder.plugin(tauri_plugin_updater::Builder::new().build())
    } else {
        builder
    };

    let result = builder
        .plugin(tauri_nspanel::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .setup(move |app| {
            let store = match (|| -> memivy_core::vault::Result<VaultStore> {
                let store = VaultStore::open(&root, None, is_dev)?;
                wiki_agent::interrupt_stale_turns(&store)?;
                Ok(store)
            })() {
                Ok(store) => store,
                Err(error) => {
                    eprintln!("Memivy could not open the library: {error}");
                    eprintln!(
                        "The library was not reset. Check its format and access permissions."
                    );
                    std::process::exit(1);
                }
            };
            app.manage(crate::models::ModelTests::default());
            let config = std::env::var_os("MEMIVY_MODEL_CONFIG")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.join("model.json"));
            let watcher = start_vault_watcher(app.handle().clone(), store.clone());
            app.manage(Workspace {
                app_dir: root,
                is_dev,
                store: RwLock::new(store),
                watcher: Mutex::new(watcher),
                ingest_coalescer: IngestCoalescer::default(),
                compiling_raws: Arc::new(Mutex::new(HashSet::new())),
                queued_raws: Arc::new(Mutex::new(HashSet::new())),
                raw_compile_cancel: Arc::new(Mutex::new(None)),
                config,
                restore_request: Mutex::new(None),
                prepared_backups: Mutex::new(HashMap::new()),
                import_request: Mutex::new(None),
                exiting: AtomicBool::new(false),
                tasks: Mutex::new(HashMap::new()),
            });
            crate::i18n::setup(app.handle());
            crate::desktop::setup(app)?;
            crate::voice::setup(app.handle())?;
            start_ingest_worker(app.handle().clone());
            crate::updates::start(app.handle().clone());
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.emit("workspace-close-request", ());
            }
            if let tauri::WindowEvent::Focused(true) = event {
                crate::i18n::refresh(window.app_handle());
                if let Some(ws) = window.app_handle().try_state::<Workspace>() {
                    if let Some(w) = ws.watcher.lock().unwrap().as_ref() {
                        w.trigger_rescan();
                    }
                    ws.enqueue_auto_ingest_pending(window.app_handle());
                }
                let _ = window.emit("resources-changed", ());
            }
        })
        .manage(crate::context_export::ContextExportJobs::default())
        .invoke_handler(tauri::generate_handler![
            crate::updates::update_status,
            crate::updates::update_set_automatic,
            crate::updates::update_check,
            crate::updates::update_download,
            crate::updates::update_install,
            crate::i18n::ui_language_snapshot,
            crate::i18n::ui_language_set,
            crate::voice::voice_status,
            crate::voice::voice_control,
            crate::voice::voice_start,
            crate::voice::voice_stop,
            crate::voice::voice_clear,
            crate::voice::voice_applied,
            crate::voice::voice_retry,
            crate::voice::voice_take_shortcut,
            vault_info,
            vault_reveal,
            vault_pick_folder,
            vault_migrate_legacy,
            raw_list,
            raw_compile,
            raw_compile_cancel,
            raw_skip,
            raw_trash,
            lint_start,
            lint_apply,
            crate::context_export::context_export_prepare,
            crate::context_export::context_export_start,
            crate::context_export::context_export_generate,
            crate::context_export::context_export_cancel,
            crate::context_export::context_export_validate,
            crate::context_export::context_export_copy,
            library_changes,
            library_agent_changes,
            library_query,
            activity_summary,
            activity_records,
            navigation_collections,
            navigation_record,
            navigation_pin,
            navigation_collect,
            navigation_save_collection,
            navigation_archive_collection,
            discussion_open,
            discussion_topic,
            discussion_messages,
            discussion_submit,
            discussion_retry,
            discussion_cancel,
            discussion_source,
            discussion_save_text,
            discussion_changes,
            discussion_undo,
            memory_receipts,
            memory_receipt_changes,
            library_detail,
            library_projects,
            library_topics,
            draft_read,
            draft_write,
            draft_clear,
            library_edit,
            library_action,
            library_rebuild,
            memory_related,
            crate::backup::backup_create,
            crate::backup::backup_prepare,
            crate::backup::backup_discard,
            crate::backup::backup_restore,
            crate::backup::backup_result,
            crate::imports::import_prepare,
            crate::imports::import_apply,
            crate::imports::import_discard,
            workspace_settings,
            workspace_close,
            crate::models::cli_detect,
            crate::models::models_clear,
            crate::models::models_load,
            crate::models::models_test,
            crate::models::models_apply,
            crate::mcp::mcp_settings,
            crate::mcp::mcp_copy_setup,
            crate::mcp::mcp_set_enabled,
            crate::mcp::mcp_diagnose,
            crate::desktop::desktop_state,
            crate::desktop::desktop_modal,
            crate::desktop::desktop_update,
            crate::desktop::desktop_open,
            crate::desktop::desktop_dismiss,
            crate::desktop::desktop_ready,
            crate::desktop::desktop_composer_resize,
            crate::desktop::desktop_expand,
            crate::desktop::desktop_handoff_ready,
            crate::desktop::desktop_drag,
            crate::desktop::desktop_menu,
            crate::desktop::desktop_login,
            crate::desktop::desktop_login_status,
            crate::desktop::desktop_exit_ready
        ])
        .build(context);

    let app = match result {
        Ok(app) => app,
        Err(_) => {
            eprintln!("Memivy failed to start; check the local environment and data directory");
            std::process::exit(1);
        }
    };
    app.run(|app, event| {
        if let tauri::RunEvent::ExitRequested { ref api, .. } = event
            && let Some(state) = app.try_state::<Workspace>()
            && !state.exiting.load(Ordering::Relaxed)
        {
            api.prevent_exit();
            crate::desktop::request_quit(app);
        }
        if let tauri::RunEvent::Reopen { .. } = event {
            let _ = crate::desktop::show_main(app);
        }
    });
}

#[cfg(test)]
mod discussion_input_tests {
    use super::*;

    fn test_store() -> (tempfile::TempDir, VaultStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = VaultStore::open(
            dir.path().join("app"),
            Some(&dir.path().join("vault")),
            true,
        )
        .unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn failed_handoff_marks_only_an_unlaunched_input_terminal() {
        let (_dir, store) = test_store();
        let id = uuid::Uuid::new_v4().to_string();
        let (_, first) = persist_discussion_input(
            &store,
            &id,
            &id,
            "Preserve my original words",
            &[],
            None,
            None,
        )
        .unwrap();
        fail_unlaunched_input(&store, &HashMap::new(), &id, "window_operation_failed").unwrap();
        let failed = wiki_agent::turn_execution(&store, &id).unwrap();
        assert_eq!(failed.input_text, "Preserve my original words");
        assert_eq!(failed.state, "failed");
        assert_eq!(
            failed.error_code.as_deref(),
            Some("window_operation_failed")
        );

        let retry = wiki_agent::retry_turn(&store, &id, &uuid::Uuid::new_v4().to_string()).unwrap();
        let task = tokio::spawn(std::future::pending::<()>());
        let tasks = HashMap::from([(id.clone(), (retry.attempt_id.clone(), task.abort_handle()))]);
        fail_unlaunched_input(&store, &tasks, &id, "window_operation_failed").unwrap();
        assert_eq!(
            wiki_agent::turn_execution(&store, &id).unwrap().state,
            "processing"
        );
        assert_ne!(retry.attempt_id, first.attempt_id);
        task.abort();

        wiki_agent::stop_turn(&store, &id, &retry.attempt_id, "cancelled", None).unwrap();
        fail_unlaunched_input(&store, &HashMap::new(), &id, "window_operation_failed").unwrap();
        assert_eq!(
            wiki_agent::turn_execution(&store, &id).unwrap().state,
            "cancelled"
        );
        assert_eq!(
            store.state_db().conversation_messages(&id).unwrap().len(),
            2
        );
    }

    #[test]
    fn redelivery_reuses_durable_input_after_its_selected_source_is_deleted() {
        let (_dir, store) = test_store();
        let rec = store
            .apply_ops(&CommitOpsRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                batch_id: None,
                turn_id: None,
                actor: OpActor::User,
                action: OpAction::Edit,
                summary: "Create budget note".into(),
                raw_ids: Vec::new(),
                consume_draft_key: None,
                ops: vec![WikiMutationOp::Create {
                    slug_hint: Some("budget".into()),
                    title: "Budget".into(),
                    summary: "80 yuan budget".into(),
                    collections: Vec::new(),
                    pinned: false,
                    sources: Vec::new(),
                    body: "The budget is 80 yuan".into(),
                }],
            })
            .unwrap();
        let page = store.read_wiki(&rec.touched_paths[0]).unwrap();
        let context = [UiSource {
            kind: "wiki".into(),
            id: page.record_key.id.clone(),
            rel_path: Some(page.record_key.rel_path.clone()),
        }];
        let id = uuid::Uuid::new_v4().to_string();
        let (_, first) = persist_discussion_input(
            &store,
            &id,
            &id,
            "  Does this plan make sense?\n",
            &context,
            None,
            None,
        )
        .unwrap();
        wiki_agent::stop_turn(&store, &id, &first.attempt_id, "failed", Some("network")).unwrap();
        store
            .trash_wiki(&page.record_key.rel_path, Some(&page.content_sha256))
            .unwrap();
        assert!(resolve_focused_paths(&store, &context).is_empty());

        let (_, replay) = persist_discussion_input(
            &store,
            &id,
            &id,
            "  Does this plan make sense?\n",
            &context,
            None,
            None,
        )
        .unwrap();
        assert_eq!(replay.turn_id, first.turn_id);
        assert_eq!(replay.user_message_id, first.user_message_id);
        assert_eq!(replay.assistant_message_id, first.assistant_message_id);
        assert!(replay.attempt_id.is_empty());
        assert_eq!(replay.focused_paths, vec![page.record_key.rel_path]);
        assert_eq!(replay.state, "failed");
        assert_eq!(
            store.state_db().conversation_messages(&id).unwrap().len(),
            2
        );
        assert!(matches!(
            persist_discussion_input(&store, &id, &id, "Another sentence", &context, None, None),
            Err(VaultError::RequestConflict)
        ));
        assert!(matches!(
            persist_discussion_input(
                &store,
                &id,
                &uuid::Uuid::new_v4().to_string(),
                "  Does this plan make sense?\n",
                &context,
                None,
                None
            ),
            Err(VaultError::RequestConflict)
        ));
    }

    #[test]
    fn lint_turn_retry_preserves_lint_routing_and_collection_scope() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("app");
        let vault_dir = dir.path().join("vault");
        let store = VaultStore::open(&app_dir, Some(&vault_dir), true).unwrap();

        let conv_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let attempt1 = uuid::Uuid::new_v4().to_string();
        store
            .state_db()
            .create_conversation(&conv_id, "Library checkup", Some("work"))
            .unwrap();
        let first = wiki_agent::begin_turn(
            &store,
            &turn_id,
            &attempt1,
            &conv_id,
            "Run checkup",
            &[],
            Some(LINT_ORIGIN_JSON),
        )
        .unwrap();
        assert!(is_lint_turn(&first));

        wiki_agent::stop_turn(&store, &turn_id, &attempt1, "failed", Some("network")).unwrap();
        let attempt2 = uuid::Uuid::new_v4().to_string();
        let retried = wiki_agent::retry_turn(&store, &turn_id, &attempt2).unwrap();
        let topic = load_topic(&store, &retried.conversation_id).unwrap();
        assert!(is_lint_turn(&retried));
        assert_eq!(topic.collection_id.as_deref(), Some("work"));

        // Normal discussion turns are never mistaken for lint turns.
        let disc_id = uuid::Uuid::new_v4().to_string();
        let (_, disc) = persist_discussion_input(
            &store,
            &disc_id,
            &disc_id,
            "Normal question",
            &[],
            None,
            None,
        )
        .unwrap();
        assert!(!is_lint_turn(&disc));
    }

    #[test]
    fn imported_raw_version_context_resolves_focus_and_discussion_source() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("app");
        let vault_dir = dir.path().join("vault");
        let store = VaultStore::open(&app_dir, Some(&vault_dir), true).unwrap();

        let imported = store
            .import_files(&memivy_core::vault::ImportFilesRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                files: vec![memivy_core::vault::ImportFileItem {
                    file_name: "notes.md".into(),
                    text: "Imported meeting notes with action items.".into(),
                }],
            })
            .unwrap();
        let raw_id = &imported.items[0].raw_id;
        let raw = store.read_raw(raw_id).unwrap();

        // ImportMemories "Organize with AI" passes `{ kind: "version", id: raw.content_sha256 }`.
        let focus_source = UiSource {
            kind: "version".into(),
            id: raw.content_sha256.clone(),
            rel_path: None,
        };
        let focused = resolve_focused_paths(&store, std::slice::from_ref(&focus_source));
        assert_eq!(focused, vec![raw.record_key.rel_path.clone()]);

        let evidence = resolve_discussion_source(&store, focus_source, None).unwrap();
        assert_eq!(
            evidence.source.rel_path.as_deref(),
            Some(raw.record_key.rel_path.as_str())
        );
        assert_eq!(evidence.title, "notes.md");
        assert!(evidence.text.contains("Imported meeting notes"));
    }

    #[test]
    fn discussion_open_undo_and_vault_swap_emit_ui_changes() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("app");
        let vault_dir = dir.path().join("vault");
        let store = VaultStore::open(&app_dir, Some(&vault_dir), true).unwrap();

        // 1. discussion_open emits a `"discussion"` change so library_topics refreshes immediately.
        let cursor0 = store.library_changes(None).unwrap().cursor;
        let conv_id = uuid::Uuid::new_v4().to_string();
        let (topic, created) =
            open_discussion_topic(&store, &conv_id, "Fresh topic", vec![], None).unwrap();
        assert!(created);
        assert_eq!(topic.id, conv_id);
        let delta1 = store.library_changes(Some(&cursor0)).unwrap();
        assert!(
            delta1
                .changes
                .iter()
                .any(|c| c.domain == "discussion" && c.entity == conv_id)
        );

        // 2. Undoing a turn's op emits `"discussion"` ui_change so Discussion messages invalidate.
        let turn_id = uuid::Uuid::new_v4().to_string();
        let attempt_id = uuid::Uuid::new_v4().to_string();
        wiki_agent::begin_turn(
            &store,
            &turn_id,
            &attempt_id,
            &conv_id,
            "Save fact",
            &[],
            None,
        )
        .unwrap();
        let rec = store
            .apply_ops(&CommitOpsRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                batch_id: None,
                turn_id: Some(turn_id.clone()),
                actor: OpActor::Ai,
                action: OpAction::Discussion,
                summary: "Saved fact".into(),
                raw_ids: Vec::new(),
                consume_draft_key: None,
                ops: vec![WikiMutationOp::Create {
                    slug_hint: Some("undo-signal".into()),
                    title: "Undo Signal".into(),
                    summary: "Verify undo emits discussion change".into(),
                    collections: Vec::new(),
                    pinned: false,
                    sources: Vec::new(),
                    body: "Body".into(),
                }],
            })
            .unwrap();
        let _ = rec;
        let cursor1 = store.library_changes(None).unwrap().cursor;
        let (undo_res, touched) = perform_discussion_undo(&store, &turn_id).unwrap();
        assert!(undo_res.conflicts.is_empty());
        assert!(undo_res.receipt.is_some());
        assert_eq!(touched, vec![(conv_id.clone(), turn_id)]);
        let delta2 = store.library_changes(Some(&cursor1)).unwrap();
        assert!(
            delta2
                .changes
                .iter()
                .any(|c| c.domain == "discussion" && c.entity == conv_id)
        );

        // 3. Vault reset helper emits all core domains so swap_store invalidates every view.
        let cursor2 = store.library_changes(None).unwrap().cursor;
        emit_vault_reset_changes(&store);
        let delta3 = store.library_changes(Some(&cursor2)).unwrap();
        let domains: HashSet<String> = delta3.changes.into_iter().map(|c| c.domain).collect();
        for expected in ["vault", "wiki", "inbox", "collection", "discussion"] {
            assert!(domains.contains(expected), "missing domain {expected}");
        }
    }

    #[test]
    fn discussion_save_text_existing_conflict_or_draft_leaves_zero_orphan_raws() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("app");
        let vault_dir = dir.path().join("vault");
        let store = VaultStore::open(&app_dir, Some(&vault_dir), true).unwrap();

        let created = store
            .apply_ops(&CommitOpsRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
                batch_id: None,
                turn_id: None,
                actor: OpActor::User,
                action: OpAction::Edit,
                summary: "Seed target".into(),
                raw_ids: Vec::new(),
                consume_draft_key: None,
                ops: vec![WikiMutationOp::Create {
                    slug_hint: Some("target-note".into()),
                    title: "Target Note".into(),
                    summary: "Initial".into(),
                    collections: Vec::new(),
                    pinned: false,
                    sources: Vec::new(),
                    body: "Original content".into(),
                }],
            })
            .unwrap();
        let page = store.read_wiki(&created.touched_paths[0]).unwrap();

        // 1. Stale expected_version must fail with Conflict and write ZERO raw files.
        let err_stale = persist_discussion_save_text(
            &store,
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
            "Appended conclusion".into(),
            "Target Note".into(),
            UiDestination::Existing {
                memory_id: page.record_key.id.clone(),
                expected_version: "stale-sha256".into(),
            },
        )
        .unwrap_err();
        assert_eq!(err_stale, VaultError::Conflict);
        assert_eq!(store.list_raw(&RawListQuery::default()).unwrap().total, 0);

        // 2. Active editor draft on target page must fail with Conflict and write ZERO raw files.
        let draft_key = format!("wiki:{}", page.record_key.rel_path);
        store
            .state_db()
            .save_draft(&draft_key, r#"{"body":"unsaved"}"#)
            .unwrap();
        let err_draft = persist_discussion_save_text(
            &store,
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
            "Appended conclusion".into(),
            "Target Note".into(),
            UiDestination::Existing {
                memory_id: page.record_key.id.clone(),
                expected_version: page.content_sha256.clone(),
            },
        )
        .unwrap_err();
        assert_eq!(err_draft, VaultError::Conflict);
        assert_eq!(store.list_raw(&RawListQuery::default()).unwrap().total, 0);

        // 3. Clearing draft lets save succeed cleanly and archives 1 raw source.
        store.state_db().clear_draft(&draft_key).unwrap();
        let ok = persist_discussion_save_text(
            &store,
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
            "Appended conclusion".into(),
            "Target Note".into(),
            UiDestination::Existing {
                memory_id: page.record_key.id.clone(),
                expected_version: page.content_sha256,
            },
        )
        .unwrap();
        assert_eq!(ok.status, "applied");
        assert_eq!(store.list_raw(&RawListQuery::default()).unwrap().total, 1);
    }
}
