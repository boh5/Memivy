//! Explicit, read-only context export from the main window over `VaultStore` & `wiki_agent`.
use crate::errors::HostError;
use crate::workspace::{HostResult, UiOrigin, Workspace, blocking, read_model, require_main};
use memivy_core::{
    vault::{VaultError, VaultStore},
    wiki_agent::{
        ContextExportSource, WikiContextSelection, WikiContextSnapshot, organize_context_export,
        prepare_wiki_context_export,
    },
};
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ContextSelection {
    pub memory_id: String,
    pub version_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContextExportSourceView {
    pub capture_id: String,
    pub recorded_at: i64,
    pub origin: UiOrigin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContextExportItemView {
    pub memory_id: String,
    pub version_id: String,
    pub title: String,
    pub body: String,
    pub created_at: i64,
    pub sources: Vec<ContextExportSourceView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContextSnapshot {
    pub items: Vec<ContextExportItemView>,
}

struct Job {
    id: String,
    abort: Option<tokio::task::AbortHandle>,
}

#[derive(Default)]
pub(crate) struct ContextExportJobs(Mutex<Option<Job>>);

impl ContextExportJobs {
    fn start(&self, id: String) -> HostResult<()> {
        if uuid::Uuid::parse_str(&id).is_err() {
            return Err(HostError::new("invalid"));
        }
        let mut slot = self
            .0
            .lock()
            .map_err(|_| HostError::new("context_export_unavailable"))?;
        if let Some(old) = slot.take().and_then(|job| job.abort) {
            old.abort();
        }
        *slot = Some(Job { id, abort: None });
        Ok(())
    }

    fn cancel(&self, id: &str) -> HostResult<()> {
        let mut slot = self
            .0
            .lock()
            .map_err(|_| HostError::new("context_export_unavailable"))?;
        if slot.as_ref().is_some_and(|job| job.id == id)
            && let Some(task) = slot.take().and_then(|job| job.abort)
        {
            task.abort();
        }
        Ok(())
    }
}

fn map_source(src: ContextExportSource) -> ContextExportSourceView {
    ContextExportSourceView {
        capture_id: src.raw_id,
        recorded_at: src.recorded_at,
        origin: UiOrigin {
            kind: src.origin.as_str().to_owned(),
            file_name: src.file_name,
            app: Some(src.source_app),
            project: src.project,
            uri: src.uri,
            conversation_id: None,
            message_id: None,
            message_role: None,
            confirmed_by: None,
            authorship: Some(src.authorship.as_str().to_owned()),
        },
    }
}

fn map_snapshot(snapshot: WikiContextSnapshot) -> ContextSnapshot {
    ContextSnapshot {
        items: snapshot
            .items
            .into_iter()
            .map(|item| ContextExportItemView {
                memory_id: item.page_id,
                version_id: item.content_sha256,
                title: item.title,
                body: item.body,
                created_at: item.updated_at,
                sources: item.sources.into_iter().map(map_source).collect(),
            })
            .collect(),
    }
}

fn to_wiki_selections(
    store: &VaultStore,
    selections: &[ContextSelection],
) -> memivy_core::vault::Result<Vec<WikiContextSelection>> {
    let mut out = Vec::with_capacity(selections.len());
    for sel in selections {
        let detail = store
            .read_wiki_by_id(&sel.memory_id)
            .or_else(|_| store.read_wiki(&sel.memory_id))?;
        out.push(WikiContextSelection {
            rel_path: detail.record_key.rel_path,
            expected_sha256: sel.version_id.clone(),
        });
    }
    Ok(out)
}

fn validate_snapshot(
    store: &VaultStore,
    snapshot: &ContextSnapshot,
) -> memivy_core::vault::Result<Vec<WikiContextSelection>> {
    if snapshot.items.is_empty() {
        return Err(VaultError::Invalid);
    }
    let selections: Vec<ContextSelection> = snapshot
        .items
        .iter()
        .map(|item| ContextSelection {
            memory_id: item.memory_id.clone(),
            version_id: item.version_id.clone(),
        })
        .collect();
    let wiki_selections = to_wiki_selections(store, &selections)?;
    let current = map_snapshot(prepare_wiki_context_export(store, &wiki_selections)?);
    if current != *snapshot {
        return Err(VaultError::Conflict);
    }
    Ok(wiki_selections)
}

fn map_prepare_error(error: VaultError) -> HostError {
    match error {
        VaultError::SearchBudget => HostError::new("context_export_budget"),
        other => HostError::from(other),
    }
}

#[tauri::command]
pub(crate) async fn context_export_prepare(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    selections: Vec<ContextSelection>,
) -> HostResult<ContextSnapshot> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    crate::updates::spawn_blocking(move || {
        let wiki_selections = to_wiki_selections(&store, &selections).map_err(map_prepare_error)?;
        let snapshot =
            prepare_wiki_context_export(&store, &wiki_selections).map_err(map_prepare_error)?;
        Ok(map_snapshot(snapshot))
    })
    .await
    .map_err(|_| HostError::new("operation_failed"))?
}

#[tauri::command]
pub(crate) fn context_export_start(
    window: tauri::WebviewWindow,
    jobs: tauri::State<'_, ContextExportJobs>,
    id: String,
) -> HostResult<()> {
    require_main(&window)?;
    jobs.start(id)
}

#[tauri::command]
pub(crate) async fn context_export_generate(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    jobs: tauri::State<'_, ContextExportJobs>,
    id: String,
    snapshot: ContextSnapshot,
    language: String,
) -> HostResult<String> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let config = read_model(&state)?;
    let store = state.store();
    let original = snapshot.clone();
    let wiki_selections = blocking(move || validate_snapshot(&store, &original)).await?;

    let task_store = state.store();
    let task = {
        let mut slot = jobs
            .0
            .lock()
            .map_err(|_| HostError::new("context_export_unavailable"))?;
        let job = slot
            .as_mut()
            .filter(|job| job.id == id && job.abort.is_none())
            .ok_or(HostError::new("cancelled"))?;
        let task = tokio::spawn(async move {
            organize_context_export(&task_store, &config, &wiki_selections, &language)
                .await
                .map(|res| res.brief_markdown)
                .map_err(HostError::from)
        });
        job.abort = Some(task.abort_handle());
        task
    };
    let result = task
        .await
        .map_err(|_| HostError::new("cancelled"))
        .and_then(|result| result);
    let store = state.store();
    let result = match result {
        Ok(body) => blocking(move || validate_snapshot(&store, &snapshot).map(|_| body)).await,
        Err(error) => Err(error),
    };
    let mut slot = jobs
        .0
        .lock()
        .map_err(|_| HostError::new("context_export_unavailable"))?;
    if !slot.as_ref().is_some_and(|job| job.id == id) {
        return Err(HostError::new("cancelled"));
    }
    slot.take();
    result
}

#[tauri::command]
pub(crate) fn context_export_cancel(
    window: tauri::WebviewWindow,
    jobs: tauri::State<'_, ContextExportJobs>,
    id: String,
) -> HostResult<()> {
    require_main(&window)?;
    jobs.cancel(&id)
}

#[tauri::command]
pub(crate) async fn context_export_validate(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    snapshot: ContextSnapshot,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let store = state.store();
    blocking(move || validate_snapshot(&store, &snapshot).map(|_| ())).await
}

#[tauri::command]
pub(crate) async fn context_export_copy(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    snapshot: ContextSnapshot,
    body: String,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    if body.trim().is_empty() || body.len() > 160 * 1024 {
        return Err(HostError::new("context_export_budget"));
    }
    let store = state.store();
    blocking(move || validate_snapshot(&store, &snapshot).map(|_| ())).await?;
    crate::clipboard::write_text(&app, body, "context_export_clipboard").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_removes_reservations_before_model_start() {
        let jobs = ContextExportJobs::default();
        let id = uuid::Uuid::new_v4().to_string();
        jobs.start(id.clone()).unwrap();
        jobs.cancel(&id).unwrap();
        assert!(jobs.0.lock().unwrap().is_none());
    }

    #[test]
    fn old_cancellation_does_not_remove_new_job() {
        let jobs = ContextExportJobs::default();
        let old = uuid::Uuid::new_v4().to_string();
        let new = uuid::Uuid::new_v4().to_string();
        jobs.start(old.clone()).unwrap();
        jobs.start(new.clone()).unwrap();
        jobs.cancel(&old).unwrap();
        assert_eq!(jobs.0.lock().unwrap().as_ref().unwrap().id, new);
    }
}
