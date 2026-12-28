//! Portable Vault `.zip` backup/restore with native file panels and restart coordination.
use crate::errors::HostError;
use crate::workspace::{HostResult, Workspace, blocking, require_main};
use memivy_core::{fs_util::write_json_pretty, vault::inspect_vault_zip};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf, sync::atomic::Ordering};
use tauri::{Emitter, Manager};

const LAST_RESTORE_RESULT_FILE: &str = "last-restore-result.json";

pub(crate) struct RestartRequest {
    pub id: String,
    pub committing: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct StagedBackup {
    pub path: PathBuf,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct PreparedRestore {
    pub id: String,
    pub memories: usize,
    pub captures: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RestoreResult {
    pub message: String,
    pub message_code: Option<String>,
    pub error_code: Option<String>,
    pub previous_backup: Option<String>,
}

async fn select_file(app: &tauri::AppHandle, save: bool) -> HostResult<Option<PathBuf>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        use objc2_app_kit::{NSModalResponseOK, NSOpenPanel, NSSavePanel};
        use objc2_foundation::{NSArray, NSString};
        let mtm = objc2::MainThreadMarker::new().expect("main thread");
        let path = if save {
            let panel = NSSavePanel::savePanel(mtm);
            panel.setCanCreateDirectories(true);
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            panel.setNameFieldStringValue(&NSString::from_str(&format!(
                "Memivy-backup-{timestamp}.zip"
            )));
            #[allow(deprecated)]
            panel.setAllowedFileTypes(Some(&NSArray::from_retained_slice(&[NSString::from_str(
                "zip",
            )])));
            panel.setMessage(Some(&NSString::from_str(&crate::i18n::text(
                &handle,
                "backupSave",
            ))));
            if panel.runModal() == NSModalResponseOK {
                panel
                    .URL()
                    .and_then(|u| u.path())
                    .map(|p| PathBuf::from(p.to_string()))
            } else {
                None
            }
        } else {
            let panel = NSOpenPanel::openPanel(mtm);
            panel.setCanChooseDirectories(false);
            panel.setCanChooseFiles(true);
            panel.setAllowsMultipleSelection(false);
            #[allow(deprecated)]
            panel.setAllowedFileTypes(Some(&NSArray::from_retained_slice(&[NSString::from_str(
                "zip",
            )])));
            panel.setMessage(Some(&NSString::from_str(&crate::i18n::text(
                &handle,
                "backupOpen",
            ))));
            if panel.runModal() == NSModalResponseOK {
                panel
                    .URL()
                    .and_then(|u| u.path())
                    .map(|p| PathBuf::from(p.to_string()))
            } else {
                None
            }
        };
        let _ = tx.send(path);
    })
    .map_err(|_| HostError::new("file_dialog_failed"))?;
    rx.await.map_err(|_| HostError::new("file_dialog_failed"))
}

#[tauri::command]
pub(crate) async fn backup_create(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<Option<String>> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let Some(path) = select_file(&app, true).await? else {
        return Ok(None);
    };
    let store = state.store();
    blocking(move || {
        store.export_backup_zip(&path, true)?;
        Ok(Some(path.to_string_lossy().into_owned()))
    })
    .await
}

#[tauri::command]
pub(crate) async fn backup_prepare(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<Option<PreparedRestore>> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let Some(path) = select_file(&app, false).await? else {
        return Ok(None);
    };
    let check_path = path.clone();
    let info = blocking(move || inspect_vault_zip(&check_path)).await?;
    let id = uuid::Uuid::new_v4().to_string();
    state
        .prepared_backups
        .lock()
        .unwrap()
        .insert(id.clone(), StagedBackup { path });
    Ok(Some(PreparedRestore {
        id,
        memories: info.wiki_count,
        captures: info.raw_count,
    }))
}

#[tauri::command]
pub(crate) async fn backup_discard(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    id: String,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    state.prepared_backups.lock().unwrap().remove(&id);
    Ok(())
}

#[tauri::command]
pub(crate) async fn backup_restore(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    id: String,
) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    {
        let state = app.state::<Workspace>();
        if !state.prepared_backups.lock().unwrap().contains_key(&id) {
            return Err(HostError::new("unavailable"));
        }
        let mut request = state.restore_request.lock().unwrap();
        if request.is_some() {
            return Err(HostError::new("restore_busy"));
        }
        *request = Some(RestartRequest {
            id,
            committing: false,
        });
    }
    crate::desktop::on_main(&app, |h| {
        crate::desktop::request_quit(&h);
        Ok(())
    })
    .await
}

#[tauri::command]
pub(crate) async fn backup_result(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
) -> HostResult<Option<RestoreResult>> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let path = state.app_dir.join(LAST_RESTORE_RESULT_FILE);
    crate::updates::spawn_blocking(move || {
        if !path.is_file() {
            return Ok(None);
        }
        let parsed = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<RestoreResult>(&bytes).ok());
        let _ = fs::remove_file(&path);
        Ok(parsed)
    })
    .await
    .map_err(|_| HostError::new("operation_failed"))?
}

pub(crate) fn cancel_restart(app: &tauri::AppHandle) {
    let state = app.state::<Workspace>();
    if let Some(request) = state.restore_request.lock().unwrap().take() {
        state.prepared_backups.lock().unwrap().remove(&request.id);
        let _ = app.emit("restore-cancelled", ());
    }
}

pub(crate) fn finish_restart(app: &tauri::AppHandle) -> bool {
    let state = app.state::<Workspace>();
    let id = {
        let mut pending = state.restore_request.lock().unwrap();
        let Some(request) = pending.as_mut() else {
            return false;
        };
        if request.committing {
            return true;
        }
        request.committing = true;
        request.id.clone()
    };
    let staged = state.prepared_backups.lock().unwrap().remove(&id);
    let Some(staged) = staged else {
        state.restore_request.lock().unwrap().take();
        let _ = app.emit("restore-cancelled", ());
        return false;
    };

    state.pause_watcher();
    let store = state.store();
    let app_dir = state.app_dir.clone();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let zip_path = staged.path;
        match blocking(move || store.restore_backup_zip(&zip_path)).await {
            Ok(res) => {
                let record = RestoreResult {
                    message: String::new(),
                    message_code: Some("restore_completed".into()),
                    error_code: None,
                    previous_backup: Some(res.previous_backup.to_string_lossy().into_owned()),
                };
                let _ = write_json_pretty(
                    &app_dir.join(LAST_RESTORE_RESULT_FILE),
                    &record,
                    Some(0o600),
                );
                app.state::<Workspace>()
                    .exiting
                    .store(true, Ordering::Relaxed);
                memivy_core::model::cli::kill_all_active_cli_processes();
                app.request_restart();
            }
            Err(error) => {
                let state = app.state::<Workspace>();
                state.restore_request.lock().unwrap().take();
                state.restart_watcher(&app);
                let _ = app.emit("restore-cancelled", ());
                crate::desktop::set_error(&app, error.to_string());
            }
        }
    });
    true
}
