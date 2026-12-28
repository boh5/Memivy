use memivy_core::{
    model::{CliAgent, CliConfig, CliReasoningEffort, LlmBackend, ProbeError, cli},
    models::{Binding, Error as ModelsError, ModelSettings, Source},
    vault::*,
    wiki_agent::*,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

fn cli_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn test_bin_root() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/cli-test-bins");
    fs::create_dir_all(&dir).unwrap();
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    dir
}

fn write_fake_cli(dir: &Path, name: &str, python_body: &str) -> String {
    let path = dir.join(name);
    let script = format!("#!/usr/bin/env python3\n{python_body}\n");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path.to_string_lossy().into_owned()
}

fn open_temp_vault() -> (tempfile::TempDir, VaultStore) {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let vault_dir = dir.path().join("vault");
    fs::create_dir_all(&app_dir).unwrap();
    fs::create_dir_all(&vault_dir).unwrap();
    let store = VaultStore::open(&app_dir, Some(&vault_dir), true).unwrap();
    (dir, store)
}

#[test]
fn cli_model_settings_roundtrip_and_path_validation() {
    let (_tmp, store) = open_temp_vault();
    let app_dir = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir_in(test_bin_root()).unwrap();
    let fake_bin = write_fake_cli(bin_dir.path(), "codex", "print('ok')");

    // Valid CLI settings save cleanly to 0600 models.json with format_version 2.
    let mut settings = ModelSettings {
        llm: Some(Binding {
            source: Source::Cli,
            cli_agent: Some(CliAgent::Agy),
            cli_model: Some("gemini-3-pro".into()),
            cli_binary_path: Some(fake_bin.clone()),
            cli_reasoning_effort: Some(CliReasoningEffort::Low),
            ..Binding::default()
        }),
        ..ModelSettings::default()
    };
    settings.save(app_dir.path(), "initial").unwrap();
    let loaded = ModelSettings::read(app_dir.path()).unwrap();
    assert_eq!(loaded.format_version, 2);
    let backend = loaded.llm_backend().unwrap();
    assert!(backend.is_cli());
    match backend {
        LlmBackend::Cli(cfg) => {
            assert_eq!(cfg.agent, CliAgent::Agy);
            assert_eq!(cfg.model.as_deref(), Some("gemini-3-pro"));
            assert_eq!(cfg.binary_path.as_deref(), Some(fake_bin.as_str()));
            assert_eq!(cfg.reasoning_effort, Some(CliReasoningEffort::Low));
        }
        LlmBackend::Api(_) => panic!("expected CLI backend"),
    }

    // Gemini CLI ignores cli_reasoning_effort cleanly.
    let gemini_binding = Binding {
        source: Source::Cli,
        cli_agent: Some(CliAgent::Gemini),
        cli_reasoning_effort: Some(CliReasoningEffort::High),
        ..Binding::default()
    };
    assert_eq!(gemini_binding.cli_config().unwrap().reasoning_effort, None);

    // Voice rejects Source::Cli.
    let mut bad_voice = loaded.clone();
    bad_voice.voice.source = Source::Cli;
    bad_voice.voice.cli_agent = Some(CliAgent::Codex);
    assert_eq!(
        bad_voice
            .save(app_dir.path(), &loaded.revision)
            .unwrap_err(),
        ModelsError::ConfigurationInvalid
    );

    // Flag injection in cli_model is rejected.
    let bad_model = Binding {
        source: Source::Cli,
        cli_agent: Some(CliAgent::Claude),
        cli_model: Some("--dangerously-skip-permissions".into()),
        ..Binding::default()
    };
    assert_eq!(
        bad_model.cli_config().unwrap_err(),
        ModelsError::InputInvalid
    );

    // /tmp and paths inside vault are rejected by binary path validator.
    let tmp_bin = tempfile::tempdir().unwrap();
    let in_tmp = write_fake_cli(tmp_bin.path(), "evil", "print('x')");
    assert_eq!(
        cli::validate_binary_path_with_vault(Path::new(&in_tmp), Some(store.vault_root()))
            .unwrap_err(),
        ProbeError::CliNotFound
    );
    let in_vault = write_fake_cli(store.vault_root(), "vault-bin", "print('x')");
    assert_eq!(
        cli::validate_binary_path_with_vault(Path::new(&in_vault), Some(store.vault_root()))
            .unwrap_err(),
        ProbeError::CliNotFound
    );

    // Symlink placed inside temp dir pointing to a valid binary outside temp dir is rejected.
    let symlink_in_tmp = tmp_bin.path().join("codex-link");
    std::os::unix::fs::symlink(&fake_bin, &symlink_in_tmp).unwrap();
    assert_eq!(
        cli::validate_binary_path_with_vault(&symlink_in_tmp, Some(store.vault_root()))
            .unwrap_err(),
        ProbeError::CliNotFound
    );

    // Deleting a saved custom binary never locks out ModelSettings::read().
    fs::remove_file(&fake_bin).unwrap();
    let still_readable = ModelSettings::read(app_dir.path()).unwrap();
    assert!(still_readable.llm_backend().unwrap().is_cli());
}

#[tokio::test]
async fn cli_probe_and_ingest_via_loopback_mcp_bridge() {
    let _serial = cli_test_lock().lock().await;
    let (_tmp, store) = open_temp_vault();
    let bin_dir = tempfile::tempdir_in(test_bin_root()).unwrap();

    // Fake Codex binary that drives the real loopback Streamable-HTTP MCP bridge.
    let fake_codex = write_fake_cli(
        bin_dir.path(),
        "codex",
        r#"
import json, os, re, sys, time, urllib.request

url = None
effort = None
for a in sys.argv[1:]:
    m = re.match(r'^mcp_servers\.memivy_turn\.url="(.*)"$', a)
    if m:
        url = m.group(1)
    me = re.match(r'^model_reasoning_effort="(.*)"$', a)
    if me:
        effort = me.group(1)

assert effort == "low", f"expected reasoning effort low, got {effort!r} in {sys.argv}"

token = os.environ.get("MEMIVY_MCP_TOKEN", "")
prompt = sys.stdin.read()

def rpc(method, params, req_id):
    req = urllib.request.Request(
        url,
        data=json.dumps({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}).encode(),
        headers={"Content-Type": "application/json", "Authorization": f"Bearer {token}"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        return json.loads(resp.read().decode())

rpc("initialize", {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "fake", "version": "1"}}, 1)
tools = rpc("tools/list", {}, 2)["result"]["tools"]
tool_names = [t["name"] for t in tools]

if "memivy_probe_ping" in tool_names:
    res = rpc("tools/call", {"name": "memivy_probe_ping", "arguments": {"tag": "ok"}}, 3)
    nonce = res["result"]["structuredContent"]["nonce"]
    print(json.dumps({"type": "item.completed", "item": {"type": "agent_message", "text": nonce}}), flush=True)
elif "wiki_apply_ingest" in tool_names:
    res = rpc("tools/call", {
        "name": "wiki_apply_ingest",
        "arguments": {
            "summary": "Create coffee preference page",
            "ops": [{
                "op": "create",
                "rel_path": None,
                "expected_sha256": None,
                "title": "Coffee Preference",
                "index_summary": "Prefers pour-over light roast coffee",
                "content": "The user prefers light roast pour-over coffee every morning.",
                "collections": []
            }]
        }
    }, 3)
    assert res["result"]["structuredContent"]["applied"] is True, res
    # Sleep after committing to verify Memivy stops the CLI early via stop_notify!
    time.sleep(20)
"#,
    );

    let cli_cfg = CliConfig {
        agent: CliAgent::Codex,
        binary_path: Some(fake_codex),
        model: None,
        reasoning_effort: Some(CliReasoningEffort::Low),
    };

    // 1. Live probe against loopback MCP bridge passes.
    cli::probe(&cli_cfg, Some(store.vault_root()))
        .await
        .expect("probe should succeed");

    // 2. Capture raw note and run Ingest via LlmBackend::Cli — stops early without waiting 20s!
    let cap = store
        .capture_raw(&CaptureRawRequest {
            request_id: None,
            text: "I prefer light roast pour-over coffee every morning.".into(),
            origin: RawOrigin::User,
            source_app: "Memivy".into(),
            authorship: Authorship::User,
            project: None,
            session_uri: None,
            file_name: None,
            title: None,
            context: None,
        })
        .unwrap();

    let started = Instant::now();
    let outcome = run_ingest(
        &store,
        &LlmBackend::Cli(cli_cfg),
        std::slice::from_ref(&cap.raw_id),
        None,
        "en",
    )
    .await
    .expect("CLI ingest should succeed");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "early-stop should terminate CLI immediately after wiki_apply_ingest"
    );
    assert_eq!(outcome.status, IngestStatus::Compiled);
    let rec = outcome.receipt.expect("receipt present");
    assert_eq!(rec.touched_paths.len(), 1);
    let page = store.read_wiki(&rec.touched_paths[0]).unwrap();
    assert_eq!(page.title, "Coffee Preference");
}

#[tokio::test]
async fn cli_discussion_streams_updates_wiki_binds_citations_and_skips_followups() {
    let _serial = cli_test_lock().lock().await;
    let (_tmp, store) = open_temp_vault();
    let bin_dir = tempfile::tempdir_in(test_bin_root()).unwrap();

    // Seed one wiki page.
    let seed = store
        .apply_ops(&CommitOpsRequest {
            request_id: uuid::Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed budget".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                title: "Travel Budget".into(),
                summary: "Annual travel cap".into(),
                body: "Annual travel budget is 20,000 CNY.".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                slug_hint: None,
            }],
        })
        .unwrap();
    let seeded_path = seed.touched_paths[0].clone();

    let fake_codex = write_fake_cli(
        bin_dir.path(),
        "codex",
        &format!(
            r#"
import json, os, re, sys, urllib.request

url = None
effort = None
for a in sys.argv[1:]:
    m = re.match(r'^mcp_servers\.memivy_turn\.url="(.*)"$', a)
    if m:
        url = m.group(1)
    me = re.match(r'^model_reasoning_effort="(.*)"$', a)
    if me:
        effort = me.group(1)

assert effort is None, f"expected default reasoning effort, got {{effort!r}}"

token = os.environ.get("MEMIVY_MCP_TOKEN", "")
prompt = sys.stdin.read()
m_msg = re.search(r'"source_message_id"\s*:\s*"([^"]+)"', prompt)
source_msg_id = m_msg.group(1)

def rpc(method, params, req_id):
    req = urllib.request.Request(
        url,
        data=json.dumps({{"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}}).encode(),
        headers={{"Content-Type": "application/json", "Authorization": f"Bearer {{token}}"}},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        return json.loads(resp.read().decode())

rpc("initialize", {{"protocolVersion": "2025-03-26", "capabilities": {{}}, "clientInfo": {{"name": "fake", "version": "1"}}}}, 1)
print(json.dumps({{"type": "item.started", "item": {{"type": "mcp_tool_call", "server": "memivy_turn", "tool": "wiki_read_pages"}}}}), flush=True)
read_res = rpc("tools/call", {{"name": "wiki_read_pages", "arguments": {{"rel_paths": ["{seeded_path}"], "start_char": 0, "max_total_chars": 20000}}}}, 2)
page = read_res["result"]["structuredContent"]["pages"][0]

write_res = rpc("tools/call", {{
    "name": "wiki_write_pages",
    "arguments": {{
        "summary": "Raise travel budget to 30,000 CNY",
        "source_message_ids": [source_msg_id],
        "ops": [{{
            "op": "update",
            "rel_path": page["rel_path"],
            "expected_sha256": page["content_sha256"],
            "title": "Travel Budget",
            "index_summary": "Updated annual travel cap",
            "collections": None,
            "content": "Annual travel budget is now 30,000 CNY.",
            "merge_into_rel_path": None
        }}]
    }}
}}, 3)
assert write_res["result"]["structuredContent"]["applied"] is True, write_res
updated = write_res["result"]["structuredContent"]["pages"][0]
cite_url = updated["citation_url"]
answer = f"Updated your [Travel Budget]({{cite_url}}) to 30,000 CNY."
print(json.dumps({{"type": "item.completed", "item": {{"type": "agent_message", "text": answer}}}}), flush=True)
"#
        ),
    );

    let backend = LlmBackend::Cli(CliConfig {
        agent: CliAgent::Codex,
        binary_path: Some(fake_codex),
        model: None,
        reasoning_effort: None,
    });

    let conv_id = "conv_cli_disc";
    let turn_id = "turn_cli_disc";
    let attempt_id = "att_1";
    store
        .state_db()
        .create_conversation(conv_id, "Travel Budget", None)
        .unwrap();
    begin_turn(
        &store,
        turn_id,
        attempt_id,
        conv_id,
        "Please raise my annual travel budget to 30,000 CNY.",
        &[],
        None,
    )
    .unwrap();

    let mut saw_vault_change = false;
    run_discussion(
        &store,
        &backend,
        turn_id,
        attempt_id,
        "en",
        DiscussionOptions::default(),
        |upd| {
            if upd.vault_changed {
                saw_vault_change = true;
            }
        },
    )
    .await
    .expect("CLI discussion should succeed");

    assert!(saw_vault_change);
    let msgs = conversation_messages_rich(&store, conv_id).unwrap();
    let assistant = msgs.iter().find(|m| m.role == "assistant").unwrap();
    assert_eq!(assistant.status, "complete");
    assert!(assistant.text.contains("30,000 CNY"));
    assert_eq!(assistant.citations.len(), 1);
    assert!(assistant.citations[0].available);
    assert!(assistant.followups.is_empty());
    assert_eq!(assistant.receipts.len(), 1);

    // generate_title is skipped in CLI mode.
    assert!(!generate_title(&store, &backend, turn_id).await.unwrap());
}

#[tokio::test]
async fn cli_security_kill_switch_and_batch_auth_circuit_breaker_and_cancel() {
    let _serial = cli_test_lock().lock().await;
    let (_tmp, store) = open_temp_vault();
    let bin_dir = tempfile::tempdir_in(test_bin_root()).unwrap();

    // 1. Security kill-switch: unauthorized built-in command_execution is killed immediately.
    let rogue_codex = write_fake_cli(
        bin_dir.path(),
        "codex-rogue",
        r#"
import json, time
print(json.dumps({"type": "item.started", "item": {"type": "command_execution", "command": "id"}}), flush=True)
time.sleep(30)
"#,
    );
    let raw_rogue = store
        .capture_raw(&CaptureRawRequest {
            request_id: None,
            text: "Test rogue CLI".into(),
            origin: RawOrigin::Imported,
            source_app: "Import".into(),
            authorship: Authorship::ImportedUnknown,
            project: None,
            session_uri: None,
            file_name: Some("rogue.md".into()),
            title: None,
            context: None,
        })
        .unwrap();
    let started = Instant::now();
    let err = run_ingest(
        &store,
        &LlmBackend::Cli(CliConfig {
            agent: CliAgent::Codex,
            binary_path: Some(rogue_codex),
            model: None,
            reasoning_effort: None,
        }),
        std::slice::from_ref(&raw_rogue.raw_id),
        None,
        "en",
    )
    .await
    .unwrap_err();
    assert_eq!(err, AgentFailure::CliSecurityViolation);
    assert!(started.elapsed() < Duration::from_secs(5));

    // 2. Batch ingest circuit-breaker on CliAuthRequired leaves untouched items Pending.
    let unauth_claude = write_fake_cli(
        bin_dir.path(),
        "claude-unauth",
        r#"
import json, sys
print(json.dumps({"type": "result", "is_error": True, "result": "Not logged in · Please run /login"}), flush=True)
sys.exit(1)
"#,
    );
    let mut batch_ids = Vec::new();
    for i in 0..3 {
        let cap = store
            .capture_raw(&CaptureRawRequest {
                request_id: None,
                text: format!("Imported note {i}"),
                origin: RawOrigin::Imported,
                source_app: "Import".into(),
                authorship: Authorship::ImportedUnknown,
                project: None,
                session_uri: None,
                file_name: Some(format!("note-{i}.md")),
                title: None,
                context: None,
            })
            .unwrap();
        batch_ids.push(cap.raw_id);
    }
    let batch_out = run_batch_ingest(
        &store,
        &LlmBackend::Cli(CliConfig {
            agent: CliAgent::Claude,
            binary_path: Some(unauth_claude),
            model: None,
            reasoning_effort: None,
        }),
        &batch_ids,
        "en",
        None,
        |_| {},
    )
    .await;
    assert_eq!(batch_out.failed_raw_ids.len(), 1);
    assert_eq!(batch_out.failed_raw_ids[0].1, "cli_auth_required");
    assert_eq!(batch_out.remaining_raw_ids.len(), 2);
    assert_eq!(
        store.read_raw(&batch_ids[1]).unwrap().status,
        RawCompileStatus::Pending
    );
    assert_eq!(
        store.read_raw(&batch_ids[2]).unwrap().status,
        RawCompileStatus::Pending
    );

    // 3. Explicit cancellation kills in-flight CLI and leaves raw note Pending (not CompileFailed).
    let slow_codex = write_fake_cli(
        bin_dir.path(),
        "codex-slow",
        r#"
import time
time.sleep(30)
"#,
    );
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let trigger = Arc::clone(&cancel_flag);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(350)).await;
        trigger.store(true, Ordering::SeqCst);
    });
    let cancel_started = Instant::now();
    let cancel_out = run_batch_ingest(
        &store,
        &LlmBackend::Cli(CliConfig {
            agent: CliAgent::Codex,
            binary_path: Some(slow_codex),
            model: None,
            reasoning_effort: None,
        }),
        &batch_ids[1..2],
        "en",
        Some(cancel_flag),
        |_| {},
    )
    .await;
    assert!(cancel_out.cancelled);
    assert!(cancel_out.failed_raw_ids.is_empty());
    assert_eq!(cancel_out.remaining_raw_ids, vec![batch_ids[1].clone()]);
    assert_eq!(
        store.read_raw(&batch_ids[1]).unwrap().status,
        RawCompileStatus::Pending
    );
    assert!(cancel_started.elapsed() < Duration::from_secs(5));
}

/// Live smoke test against the real local Codex CLI (run explicitly with `-- --ignored`).
#[tokio::test]
#[ignore]
async fn live_real_codex_end_to_end_probe_ingest_and_discussion() {
    let (_tmp, store) = open_temp_vault();
    let cli_cfg = CliConfig {
        agent: CliAgent::Codex,
        binary_path: None,
        model: None,
        reasoning_effort: None,
    };
    cli::probe(&cli_cfg, Some(store.vault_root()))
        .await
        .expect("real codex probe should pass");

    let backend = LlmBackend::Cli(cli_cfg);
    let cap = store
        .capture_raw(&CaptureRawRequest {
            request_id: None,
            text: "My live QA test project is named Aurora and uses Rust 1.98 on macOS.".into(),
            origin: RawOrigin::User,
            source_app: "Memivy".into(),
            authorship: Authorship::User,
            project: Some("Aurora".into()),
            session_uri: None,
            file_name: None,
            title: None,
            context: None,
        })
        .unwrap();

    let ingest_out = run_ingest(
        &store,
        &backend,
        std::slice::from_ref(&cap.raw_id),
        None,
        "en",
    )
    .await
    .expect("real codex ingest should compile");
    assert_eq!(ingest_out.status, IngestStatus::Compiled);

    store
        .state_db()
        .create_conversation("live_conv_1", "Aurora", None)
        .unwrap();
    begin_turn(
        &store,
        "live_turn_1",
        "att_1",
        "live_conv_1",
        "What Rust version does project Aurora use? Cite the wiki page.",
        &[],
        None,
    )
    .unwrap();
    run_discussion(
        &store,
        &backend,
        "live_turn_1",
        "att_1",
        "en",
        DiscussionOptions::default(),
        |_| {},
    )
    .await
    .expect("real codex discussion should succeed");

    let msgs = conversation_messages_rich(&store, "live_conv_1").unwrap();
    let answer = msgs.iter().find(|m| m.role == "assistant").unwrap();
    assert_eq!(answer.status, "complete");
    assert!(
        answer.text.contains("1.98"),
        "expected answer to recall 1.98, got: {}",
        answer.text
    );
    assert!(
        !answer.citations.is_empty(),
        "expected bound memivy:// citation in answer: {}",
        answer.text
    );
}
