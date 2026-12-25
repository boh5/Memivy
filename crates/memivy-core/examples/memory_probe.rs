//! Multi-process VaultStore verification harness for `scripts/verify_*.py`.
//! Runs only against explicit isolated temporary directories.
use memivy_core::{
    vault::{
        Authorship, CaptureRawRequest, CommitOpsRequest, OpAction, OpActor, RawOrigin, VaultError,
        VaultStore, WikiMutationOp, detect_legacy_db, inspect_vault_zip, migrate_legacy_db,
    },
    wiki_agent,
};
use serde_json::json;
use std::{
    env,
    io::{self, Write},
    path::PathBuf,
    process,
    time::Duration,
};
use uuid::Uuid;

fn open_store(app_dir: &PathBuf) -> VaultStore {
    let vault_dir = app_dir.join("vault");
    match VaultStore::open(app_dir, Some(&vault_dir), true) {
        Ok(store) => store,
        Err(VaultError::Busy) => process::exit(75),
        Err(err) => {
            eprintln!("{err}");
            process::exit(1);
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("Usage: memory_probe <app_dir> <command> [args...]");
        process::exit(2);
    }
    let app_dir = PathBuf::from(&args[1]);
    let cmd = args[2].as_str();
    match cmd {
        "diagnostics" => {
            let store = open_store(&app_dir);
            let info = store.vault_info(None).unwrap();
            println!(
                "{}",
                json!({
                    "integrity": "ok",
                    "vault_id": info.vault_id,
                    "vault_path": info.path,
                    "wiki_count": info.wiki_count,
                    "raw_count": info.raw_count,
                    "pending_count": info.pending_count,
                    "trash_count": info.trash_count
                })
            );
        }
        "capture" => {
            let store = open_store(&app_dir);
            let request_id = args
                .get(3)
                .cloned()
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let text = args
                .get(4)
                .cloned()
                .unwrap_or_else(|| "Synthetic capture".into());
            let res = store
                .capture_raw(&CaptureRawRequest {
                    request_id: Some(request_id),
                    text,
                    origin: RawOrigin::User,
                    source_app: "Probe".into(),
                    authorship: Authorship::User,
                    project: None,
                    session_uri: None,
                    file_name: None,
                    title: None,
                    context: None,
                })
                .unwrap();
            println!("{}", serde_json::to_string(&res).unwrap());
        }
        "create-wiki" => {
            let store = open_store(&app_dir);
            let title = args
                .get(3)
                .cloned()
                .unwrap_or_else(|| "Synthetic Page".into());
            let body = args
                .get(4)
                .cloned()
                .unwrap_or_else(|| "Synthetic wiki body.".into());
            let rec = store
                .apply_ops(&CommitOpsRequest {
                    request_id: Uuid::new_v4().to_string(),
                    batch_id: None,
                    turn_id: None,
                    actor: OpActor::User,
                    action: OpAction::Edit,
                    summary: format!("Created {title}"),
                    raw_ids: Vec::new(),
                    consume_draft_key: None,
                    ops: vec![WikiMutationOp::Create {
                        slug_hint: None,
                        title,
                        summary: String::new(),
                        collections: Vec::new(),
                        pinned: false,
                        sources: Vec::new(),
                        body,
                    }],
                })
                .unwrap();
            println!("{}", serde_json::to_string(&rec).unwrap());
        }
        "hold" => {
            let store = open_store(&app_dir);
            let request_id = args[3].clone();
            let text = args[4].clone();
            let res = store
                .capture_raw(&CaptureRawRequest {
                    request_id: Some(request_id),
                    text,
                    origin: RawOrigin::User,
                    source_app: "Probe".into(),
                    authorship: Authorship::User,
                    project: None,
                    session_uri: None,
                    file_name: None,
                    title: None,
                    context: None,
                })
                .unwrap();
            println!("{}", serde_json::to_string(&res).unwrap());
            io::stdout().flush().unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
        "hold-wiki" => {
            let store = open_store(&app_dir);
            let title = args[3].clone();
            let body = args[4].clone();
            let rec = store
                .apply_ops(&CommitOpsRequest {
                    request_id: Uuid::new_v4().to_string(),
                    batch_id: None,
                    turn_id: None,
                    actor: OpActor::User,
                    action: OpAction::Edit,
                    summary: format!("Created {title}"),
                    raw_ids: Vec::new(),
                    consume_draft_key: None,
                    ops: vec![WikiMutationOp::Create {
                        slug_hint: None,
                        title,
                        summary: String::new(),
                        collections: Vec::new(),
                        pinned: false,
                        sources: Vec::new(),
                        body,
                    }],
                })
                .unwrap();
            println!("{}", serde_json::to_string(&rec).unwrap());
            io::stdout().flush().unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
        "hold-turn" => {
            let store = open_store(&app_dir);
            let conv_id = Uuid::new_v4().to_string();
            let turn_id = Uuid::new_v4().to_string();
            let attempt_id = Uuid::new_v4().to_string();
            store
                .state_db()
                .create_conversation(&conv_id, "Fault check", None)
                .unwrap();
            wiki_agent::begin_turn(
                &store,
                &turn_id,
                &attempt_id,
                &conv_id,
                "Check interrupted turn recovery",
                &[],
                None,
            )
            .unwrap();
            println!("{turn_id}");
            io::stdout().flush().unwrap();
            std::thread::sleep(Duration::from_secs(60));
        }
        "recover-turn" => {
            let store = open_store(&app_dir);
            let recovered = wiki_agent::interrupt_stale_turns(&store).unwrap();
            println!("{}", json!({ "recovered": recovered }));
        }
        "backup" => {
            let store = open_store(&app_dir);
            let target = PathBuf::from(&args[3]);
            let info = store.export_backup_zip(&target, true).unwrap();
            println!("{}", serde_json::to_string(&info).unwrap());
        }
        "inspect-backup" => {
            let target = PathBuf::from(&args[3]);
            let info = inspect_vault_zip(&target).unwrap();
            println!("{}", serde_json::to_string(&info).unwrap());
        }
        "restore" => {
            let store = open_store(&app_dir);
            let zip_path = PathBuf::from(&args[3]);
            let res = store.restore_backup_zip(&zip_path).unwrap();
            println!("{}", serde_json::to_string(&res).unwrap());
        }
        "detect-legacy" => {
            let detected = detect_legacy_db(&app_dir, None);
            println!(
                "{}",
                json!({
                    "status": detected.status,
                    "counts": detected.counts,
                    "obsolete_embedding_cache_bytes": detected.obsolete_embedding_cache_bytes
                })
            );
        }
        "migrate-legacy" => {
            let vault_dir = app_dir.join("vault");
            let res = migrate_legacy_db(&app_dir, &vault_dir, false, None).unwrap();
            println!(
                "{}",
                json!({
                    "migrated_wiki": res.migrated_wiki,
                    "migrated_raw": res.migrated_raw,
                    "migrated_versions": res.migrated_versions,
                    "migrated_trash": res.migrated_trash,
                    "migrated_conversations": res.migrated_conversations,
                    "backup_path": res.backup_path
                })
            );
        }
        other => {
            eprintln!("Unknown command: {other}");
            process::exit(2);
        }
    }
}
