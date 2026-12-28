use memivy_core::{
    model::{LlmBackend, ModelConfig, Provider},
    vault::*,
    wiki_agent::*,
};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

// =============================================================================
// Local Mock HTTP/SSE Model Server (Supports OpenAI-Compatible & Anthropic)
// =============================================================================

struct MockServer {
    thread: Option<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
}

impl MockServer {
    fn join(mut self) {
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

type CapturedRequests = Arc<Mutex<Vec<Value>>>;

struct MockReply {
    status: u16,
    body: String,
    is_sse: bool,
}

impl MockReply {
    fn sse(body: String) -> Self {
        Self {
            status: 200,
            body,
            is_sse: true,
        }
    }
    fn json_body(body: Value) -> Self {
        Self {
            status: 200,
            body: body.to_string(),
            is_sse: false,
        }
    }
    fn status(status: u16) -> Self {
        Self {
            status,
            body: r#"{"error":"simulated"}"#.into(),
            is_sse: false,
        }
    }
}

fn spawn_mock(
    provider: Provider,
    expected_requests: usize,
    mut handler: impl FnMut(usize, &Value) -> MockReply + Send + 'static,
) -> (LlmBackend, CapturedRequests, MockServer) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = match provider {
        Provider::OpenaiCompatible | Provider::OpenaiResponses => format!("http://{addr}/v1"),
        Provider::Anthropic | Provider::Gemini => format!("http://{addr}"),
    };
    let config = ModelConfig {
        provider,
        base_url,
        model: "claude-sonnet-4-5".into(),
        api_key: Some("test-key".into()),
        max_output_tokens: Some(4096),
        output_token_parameter: Default::default(),
        disable_reasoning: false,
    };
    let requests: CapturedRequests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();

    let thread = std::thread::spawn(move || {
        for idx in 0..expected_requests {
            let start = Instant::now();
            let mut stream = loop {
                if stopped.load(Ordering::Relaxed) {
                    return;
                }
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            start.elapsed() < Duration::from_secs(15),
                            "Timed out waiting for mock request {idx}"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("Accept failed: {e}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                let mut byte = [0u8; 1];
                stream.read_exact(&mut byte).unwrap();
                header.push(byte[0]);
            }
            let content_len: usize = String::from_utf8_lossy(&header)
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse().ok())
                })
                .unwrap_or(0);
            let mut body_bytes = vec![0u8; content_len];
            stream.read_exact(&mut body_bytes).unwrap();
            let req_json: Value = serde_json::from_slice(&body_bytes).unwrap();
            log.lock().unwrap().push(req_json.clone());

            let reply = handler(idx, &req_json);
            let ct = if reply.is_sse {
                "text/event-stream"
            } else {
                "application/json"
            };
            let resp_head = format!(
                "HTTP/1.1 {} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.status,
                reply.body.len()
            );
            let _ = stream.write_all(resp_head.as_bytes());
            let _ = stream.write_all(reply.body.as_bytes());
        }
    });

    (
        LlmBackend::Api(config),
        requests,
        MockServer {
            thread: Some(thread),
            stop,
        },
    )
}

fn openai_sse_tool(call_id: &str, name: &str, args: Value) -> MockReply {
    let delta = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": args.to_string()}
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    MockReply::sse(format!("data: {delta}\n\ndata: [DONE]\n\n"))
}

fn openai_sse_text(text: &str) -> MockReply {
    let delta = json!({
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": text},
            "finish_reason": "stop"
        }]
    });
    MockReply::sse(format!("data: {delta}\n\ndata: [DONE]\n\n"))
}

fn anthropic_sse_text(text: &str) -> MockReply {
    let events = [
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ];
    let body: String = events
        .into_iter()
        .map(|e| format!("data: {e}\n\n"))
        .collect();
    MockReply::sse(body)
}

fn open_test_vault() -> (tempfile::TempDir, VaultStore) {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path().join("app");
    let vault_dir = dir.path().join("vault");
    let store = VaultStore::open(&app_dir, Some(&vault_dir), true).unwrap();
    (dir, store)
}

fn capture_user_raw(store: &VaultStore, text: &str) -> CaptureRawResult {
    store
        .capture_raw(&CaptureRawRequest {
            request_id: Some(Uuid::new_v4().to_string()),
            text: text.into(),
            origin: RawOrigin::User,
            source_app: "Memivy".into(),
            authorship: Authorship::User,
            project: None,
            session_uri: None,
            file_name: None,
            title: None,
            context: None,
        })
        .unwrap()
}

fn count_cache_control_markers(req: &Value) -> usize {
    let has = |v: &Value| v.get("cache_control").is_some_and(|c| !c.is_null());
    let mut n = usize::from(has(req));
    if let Some(tools) = req.get("tools").and_then(Value::as_array) {
        n += tools.iter().filter(|t| has(t)).count();
    }
    if let Some(system) = req.get("system").and_then(Value::as_array) {
        n += system.iter().filter(|s| has(s)).count();
    }
    if let Some(msgs) = req.get("messages").and_then(Value::as_array) {
        for m in msgs {
            if let Some(parts) = m.get("content").and_then(Value::as_array) {
                n += parts.iter().filter(|p| has(p)).count();
            }
        }
    }
    n
}

fn assert_strict_flat_schema(schema: &Value) {
    assert!(
        schema.get("anyOf").is_none() && schema.get("oneOf").is_none(),
        "Schema must not contain anyOf/oneOf: {schema}"
    );
    if schema.get("type").and_then(Value::as_str) == Some("object") {
        assert_eq!(
            schema.get("additionalProperties"),
            Some(&json!(false)),
            "Object schema must set additionalProperties=false: {schema}"
        );
        let props = schema["properties"].as_object().unwrap();
        let req: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for key in props.keys() {
            assert!(
                req.contains(&key.as_str()),
                "Strict schema missing required key '{key}': {schema}"
            );
            assert_strict_flat_schema(&props[key]);
        }
    }
    if let Some(items) = schema.get("items") {
        assert_strict_flat_schema(items);
    }
}

// =============================================================================
// Tests
// =============================================================================

#[test]
fn all_tool_schemas_are_flat_strict_tools_compatible() {
    for def in tools::ingest_tool_definitions(2)
        .into_iter()
        .chain(tools::query_tool_definitions(DiscussionOptions::default()))
        .chain(tools::lint_tool_definitions())
    {
        assert_strict_flat_schema(&def.parameters);
    }
}

#[test]
fn ingest_coalescer_batches_up_to_three_or_after_debounce_window() {
    let coalescer = IngestCoalescer::new(Duration::from_secs(3), 3);
    let t0 = Instant::now();
    assert!(coalescer.push_at("r1".into(), t0).is_none());
    assert!(
        coalescer
            .push_at("r2".into(), t0 + Duration::from_secs(1))
            .is_none()
    );
    // Before 3s elapses since r2, not ready yet.
    assert!(
        coalescer
            .drain_ready_at(t0 + Duration::from_secs(3))
            .is_none()
    );
    // Pushing a 3rd note flushes immediately.
    let batch = coalescer
        .push_at("r3".into(), t0 + Duration::from_secs(2))
        .unwrap();
    assert_eq!(batch, vec!["r1", "r2", "r3"]);

    // Single note flushes once 3s elapses.
    assert!(
        coalescer
            .push_at("r4".into(), t0 + Duration::from_secs(5))
            .is_none()
    );
    let flushed = coalescer
        .drain_ready_at(t0 + Duration::from_secs(8))
        .unwrap();
    assert_eq!(flushed, vec!["r4"]);
}

#[tokio::test]
async fn anthropic_discussion_injects_two_system_blocks_with_max_four_cache_markers() {
    let (_dir, store) = open_test_vault();
    let conv_id = Uuid::new_v4().to_string();
    store
        .state_db()
        .create_conversation(&conv_id, "Cache test", None)
        .unwrap();
    let turn_id = Uuid::new_v4().to_string();
    let attempt = Uuid::new_v4().to_string();
    begin_turn(
        &store,
        &turn_id,
        &attempt,
        &conv_id,
        "Hello Memivy",
        &[],
        None,
    )
    .unwrap();

    // 1 turn + 1 followups call.
    let (config, requests, server) = spawn_mock(Provider::Anthropic, 2, |idx, _| match idx {
        0 => anthropic_sse_text("Hello! Everything is ready."),
        _ => anthropic_sse_text(r#"["Review my projects", "Check recent notes"]"#),
    });

    run_discussion(
        &store,
        &config,
        &turn_id,
        &attempt,
        "en",
        DiscussionOptions::default(),
        |_| {},
    )
    .await
    .unwrap();
    server.join();

    let captured = requests.lock().unwrap();
    let first = &captured[0];
    let system_blocks = first["system"].as_array().unwrap();
    assert_eq!(
        system_blocks.len(),
        2,
        "Anthropic must receive 2 system blocks"
    );
    assert_eq!(
        system_blocks[0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        system_blocks[1]["cache_control"],
        json!({"type": "ephemeral"})
    );
    let total_markers = count_cache_control_markers(first);
    assert!(
        total_markers <= 4,
        "Anthropic cache_control markers must never exceed 4, got {total_markers}"
    );
    assert_eq!(total_markers, 4);
}

#[tokio::test]
async fn ingest_single_pass_create_append_ceiling_offline_fail_and_undo_no_loop() {
    let (_dir, store) = open_test_vault();
    store
        .save_collection(None, "Work", "Work decisions")
        .unwrap();

    // 1. Single-pass CREATE (1 LLM step!) on a new topic.
    let raw1 = capture_user_raw(&store, "Decided to use SQLite FTS5 instead of vector RAG.");
    let (config, requests, server) = spawn_mock(Provider::OpenaiCompatible, 1, |_, req| {
        assert_eq!(req["parallel_tool_calls"], json!(false));
        // OpenAI-compatible concatenates into a single leading system message.
        let sys_count = req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "system")
            .count();
        assert_eq!(sys_count, 1);
        openai_sse_tool(
            "call_create",
            "wiki_apply_ingest",
            json!({
                "summary": "Created storage decision page",
                "ops": [{
                    "op": "create",
                    "rel_path": null,
                    "expected_sha256": null,
                    "title": "Storage Architecture",
                    "index_summary": "Use SQLite FTS5 instead of vector RAG.",
                    "collections": ["work"],
                    "content": "- [Decided] Use SQLite FTS5 instead of vector RAG."
                }]
            }),
        )
    });

    let out = run_ingest(
        &store,
        &config,
        std::slice::from_ref(&raw1.raw_id),
        None,
        "en",
    )
    .await
    .unwrap();
    server.join();
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(out.status, IngestStatus::Compiled);
    let receipt = out.receipt.unwrap();
    let created_path = receipt.touched_paths[0].clone();
    assert_eq!(
        store.read_raw(&raw1.raw_id).unwrap().status,
        RawCompileStatus::Compiled
    );

    // 2. Undo the ingest -> raw1 becomes `undone` (NOT `pending`), preventing auto-compile loops!
    let undo = store.undo_op(&receipt.op_id).unwrap();
    assert!(undo.receipt.is_some());
    assert!(undo.conflicts.is_empty());
    let after_undo = store.read_raw(&raw1.raw_id).unwrap();
    assert_eq!(after_undo.status, RawCompileStatus::Undone);
    assert_eq!(
        store
            .list_raw(&RawListQuery {
                status: Some(RawCompileStatus::Pending),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .pending_count,
        0
    );
    assert!(store.read_wiki(&created_path).is_err());

    // 3. Re-create a long wiki page (5,900 chars) and verify append ceiling (6,000 chars)
    //    AND full-read requirement!
    let long_body = "a".repeat(5_900);
    let page_rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed long page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("long-notes".into()),
                title: "Long Notes".into(),
                summary: "Large page near append ceiling.".into(),
                collections: vec!["work".into()],
                pinned: false,
                sources: vec![],
                body: long_body.clone(),
            }],
        })
        .unwrap();
    let long_path = page_rec.touched_paths[0].clone();
    let long_sha = store.read_wiki(&long_path).unwrap().content_sha256;

    let raw2 = capture_user_raw(&store, "Extra note that pushes long-notes over 6000 chars.");
    let lp = long_path.clone();
    let ls = long_sha.clone();
    let (config2, _reqs2, server2) = spawn_mock(Provider::OpenaiCompatible, 3, move |idx, req| {
        match idx {
            0 => openai_sse_tool("call_read", "wiki_read_pages", json!({"rel_paths": [lp]})),
            1 => {
                // Try appending 200 chars -> exceeds 6000 ceiling -> Rust rejects!
                openai_sse_tool(
                    "call_append_over",
                    "wiki_apply_ingest",
                    json!({
                        "summary": "Append to long page",
                        "ops": [{
                            "op": "append",
                            "rel_path": lp,
                            "expected_sha256": ls,
                            "title": "Long Notes",
                            "index_summary": null,
                            "collections": null,
                            "content": "b".repeat(200)
                        }]
                    }),
                )
            }
            _ => {
                // Verify Rust returned the 6000-char append ceiling diagnostic.
                let last_msg = req["messages"].as_array().unwrap().last().unwrap();
                assert!(
                    last_msg["content"]
                        .as_str()
                        .unwrap()
                        .contains("6000-char append ceiling")
                );
                // Self-repair: create a focused subpage instead!
                openai_sse_tool(
                    "call_create_focused",
                    "wiki_apply_ingest",
                    json!({
                        "summary": "Created focused follow-up page",
                        "ops": [{
                            "op": "create",
                            "rel_path": null,
                            "expected_sha256": null,
                            "title": "Focused Followup",
                            "index_summary": "Extra note separated from long page.",
                            "collections": ["work"],
                            "content": "Extra note separated cleanly."
                        }]
                    }),
                )
            }
        }
    });

    let out2 = run_ingest(
        &store,
        &config2,
        std::slice::from_ref(&raw2.raw_id),
        None,
        "en",
    )
    .await
    .unwrap();
    server2.join();
    assert_eq!(out2.status, IngestStatus::Compiled);
    assert_eq!(
        store.read_raw(&raw2.raw_id).unwrap().status,
        RawCompileStatus::Compiled
    );

    // 4. Offline / API 500 failure records `compile_failed` with zero retries.
    let raw3 = capture_user_raw(&store, "Offline note when API is down.");
    let (config3, reqs3, server3) =
        spawn_mock(Provider::OpenaiCompatible, 1, |_, _| MockReply::status(503));
    let err = run_ingest(
        &store,
        &config3,
        std::slice::from_ref(&raw3.raw_id),
        None,
        "en",
    )
    .await
    .unwrap_err();
    server3.join();
    assert_eq!(err, AgentFailure::Network);
    assert_eq!(reqs3.lock().unwrap().len(), 1);
    assert_eq!(
        store.read_raw(&raw3.raw_id).unwrap().status,
        RawCompileStatus::CompileFailed
    );
}

#[tokio::test]
async fn query_tier2_scaling_citations_and_raw_first_wiki_updates() {
    let (_dir, store) = open_test_vault();
    store
        .save_collection(None, "Projects", "Active engineering projects")
        .unwrap();

    // Seed 155 wiki pages -> automatically promotes `index.md` to Tier 2 (`> 150` pages)!
    let mut ops = Vec::new();
    for i in 0..155 {
        ops.push(WikiMutationOp::Create {
            slug_hint: Some(format!("project-note-{i:03}")),
            title: format!("Project Note {i:03}"),
            summary: format!("Summary for note {i:03}"),
            collections: vec!["projects".into()],
            pinned: i == 0,
            sources: vec![],
            body: if i == 42 {
                "Budget constraint: maximum $500/month for cloud tooling.".into()
            } else {
                format!("Body content for project note {i:03}.")
            },
        });
    }
    store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Import,
            summary: "Seed 155 pages".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops,
        })
        .unwrap();

    let index_text = store.read_index().unwrap();
    assert!(
        index_text.contains("## Collections"),
        "Expected Tier-2 index.md: {index_text}"
    );
    assert!(index_text.contains("## Pinned"));
    assert!(
        !index_text.contains("Project Note 042"),
        "Unpinned Tier-2 page must not bloat root index.md"
    );

    let note42 = store.read_wiki("wiki/project-note-042.md").unwrap();
    let note42_id = note42.record_key.id.clone();
    let note42_sha = note42.content_sha256.clone();

    let conv_id = Uuid::new_v4().to_string();
    store
        .state_db()
        .create_conversation(&conv_id, "Budget check", None)
        .unwrap();
    let turn_id = Uuid::new_v4().to_string();
    let attempt = Uuid::new_v4().to_string();
    let exec = begin_turn(
        &store,
        &turn_id,
        &attempt,
        &conv_id,
        "What is our budget constraint? Also I decided to raise the cap to $800/month.",
        &[],
        None,
    )
    .unwrap();
    let user_msg_id = exec.user_message_id.clone();

    let p42_id = note42_id.clone();
    let p42_sha = note42_sha.clone();
    let umsg = user_msg_id.clone();

    let (config, _reqs, server) = spawn_mock(Provider::OpenaiCompatible, 5, move |idx, req| {
        match idx {
            0 => {
                // Verify dynamic recent_wiki_pages is in Block 3 (user message), not index.md.
                let user_msg = req["messages"][1]["content"].as_str().unwrap();
                assert!(user_msg.contains("recent_wiki_pages"));
                openai_sse_tool(
                    "call_idx",
                    "wiki_read_index",
                    json!({"collection_id": "projects", "offset": 0, "limit": 100}),
                )
            }
            1 => openai_sse_tool(
                "call_read",
                "wiki_read_pages",
                json!({"rel_paths": ["wiki/project-note-042.md"], "start_char": 0, "max_total_chars": 16000}),
            ),
            2 => openai_sse_tool(
                "call_write",
                "wiki_write_pages",
                json!({
                    "summary": "Updated budget cap to $800/month",
                    "source_message_ids": [umsg],
                    "ops": [{
                        "op": "update",
                        "rel_path": "wiki/project-note-042.md",
                        "expected_sha256": p42_sha,
                        "merge_into_rel_path": null,
                        "title": "Project Note 042",
                        "index_summary": "Cloud tooling budget raised to $800/month.",
                        "collections": null,
                        "content": "Budget constraint: [Decided] maximum $800/month for cloud tooling (raised from $500/month)."
                    }]
                }),
            ),
            3 => openai_sse_text(&format!(
                "Previously it was $500/month, now updated to $800/month in [Project Note 042](memivy://wiki/{p42_id})."
            )),
            _ => openai_sse_text(r#"["Review other project constraints", "Check monthly spend"]"#),
        }
    });

    run_discussion(
        &store,
        &config,
        &turn_id,
        &attempt,
        "en",
        DiscussionOptions::default(),
        |_| {},
    )
    .await
    .unwrap();
    server.join();

    // Verify raw-first archival + wiki update + citation binding.
    let updated = store.read_wiki("wiki/project-note-042.md").unwrap();
    assert!(updated.body.contains("$800/month"));
    assert_eq!(
        updated.sources.len(),
        1,
        "User message must be archived in raw/ first"
    );
    let raw_src = store.read_raw(&updated.sources[0].raw_id).unwrap();
    assert_eq!(raw_src.frontmatter.origin, RawOrigin::Discussion);

    let rich = conversation_messages_rich(&store, &conv_id).unwrap();
    let assistant_msg = rich.iter().find(|m| m.role == "assistant").unwrap();
    assert_eq!(assistant_msg.status, "complete");
    assert_eq!(assistant_msg.receipts.len(), 1);
    assert_eq!(assistant_msg.citations.len(), 1);
    assert_eq!(assistant_msg.citations[0].target_id, note42_id);
    assert!(!assistant_msg.citations[0].edited_since_cited);

    // Edit page externally -> citation detects `edited_since_cited = true`!
    store
        .edit_wiki_page(
            &Uuid::new_v4().to_string(),
            "wiki/project-note-042.md",
            &updated.content_sha256,
            "Project Note 042",
            "Budget updated again.",
            vec!["projects".into()],
            false,
            "Budget constraint: maximum $900/month.",
            None,
        )
        .unwrap();
    let evidence =
        resolve_citation_evidence(&store, &assistant_msg.id, RecordKind::Wiki, &note42_id).unwrap();
    assert!(evidence.edited_since_cited);
}

#[tokio::test]
async fn lint_proposes_diffs_enforces_raw_read_and_detects_apply_conflicts() {
    let (_dir, store) = open_test_vault();
    let r_old = capture_user_raw(&store, "Considering Postgres for local storage.");
    let r_new = capture_user_raw(&store, "Decided on SQLite FTS5 for local storage.");

    let seed = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed two duplicate pages".into(),
            raw_ids: vec![r_old.raw_id.clone(), r_new.raw_id.clone()],
            consume_draft_key: None,
            ops: vec![
                WikiMutationOp::Create {
                    slug_hint: Some("db-choice-a".into()),
                    title: "Database Storage Choice".into(),
                    summary: "Considering Postgres for local storage.".into(),
                    collections: vec![],
                    pinned: false,
                    sources: vec![r_old.rel_path.clone()],
                    body: "Considering Postgres for local storage.".into(),
                },
                WikiMutationOp::Create {
                    slug_hint: Some("db-choice-b".into()),
                    title: "Database Storage Choice Final".into(),
                    summary: "Decided on SQLite FTS5.".into(),
                    collections: vec![],
                    pinned: false,
                    sources: vec![r_new.rel_path.clone()],
                    body: "Decided on SQLite FTS5 for local storage.".into(),
                },
            ],
        })
        .unwrap();
    let p_a = seed.touched_paths[0].clone();
    let p_b = seed.touched_paths[1].clone();
    let sha_a = store.read_wiki(&p_a).unwrap().content_sha256;
    let sha_b = store.read_wiki(&p_b).unwrap().content_sha256;

    let conv_id = Uuid::new_v4().to_string();
    store
        .state_db()
        .create_conversation(&conv_id, "Vault Lint", None)
        .unwrap();
    let turn_id = Uuid::new_v4().to_string();
    let attempt = Uuid::new_v4().to_string();
    begin_turn(
        &store,
        &turn_id,
        &attempt,
        &conv_id,
        "Run health check",
        &[],
        None,
    )
    .unwrap();

    let pa = p_a.clone();
    let pb = p_b.clone();
    let sa = sha_a.clone();
    let sb = sha_b.clone();
    let ra_path = r_old.rel_path.clone();
    let rb_path = r_new.rel_path.clone();

    let (config, _reqs, server) = spawn_mock(Provider::OpenaiCompatible, 5, move |idx, req| {
        match idx {
            0 => openai_sse_tool(
                "lint_read_pages",
                "wiki_read_pages",
                json!({"rel_paths": [pa, pb], "start_char": 0, "max_total_chars": 16000}),
            ),
            1 => {
                // Attempt contradiction proposal WITHOUT calling raw_read first -> must be rejected!
                openai_sse_tool(
                    "lint_bad_contra",
                    "lint_propose_finding",
                    json!({
                        "kind": "contradiction",
                        "severity": "high",
                        "title": "Unverified contradiction",
                        "explanation": "Conflicting database choice",
                        "evidence_raw_paths": [ra_path],
                        "resolution_mode": "proposed_ops",
                        "ops": [{
                            "op": "update",
                            "rel_path": pa,
                            "expected_sha256": sa,
                            "merge_into_rel_path": null,
                            "title": "Database Storage Choice",
                            "index_summary": "Decided on SQLite FTS5.",
                            "collections": null,
                            "content": "Decided on SQLite FTS5."
                        }]
                    }),
                )
            }
            2 => {
                // Verify Rust rejected the unverified contradiction proposal.
                let last = req["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                assert!(last.contains("call raw_read"));
                openai_sse_tool(
                    "lint_raw_read",
                    "raw_read",
                    json!({"raw_paths": [ra_path, rb_path], "max_total_chars": 8000}),
                )
            }
            3 => openai_sse_tool(
                "lint_merge",
                "lint_propose_finding",
                json!({
                    "kind": "duplicate",
                    "severity": "high",
                    "title": "Merge duplicate database pages",
                    "explanation": "Both pages cover the local database decision; SQLite FTS5 superseded Postgres.",
                    "evidence_raw_paths": [ra_path, rb_path],
                    "resolution_mode": "proposed_ops",
                    "ops": [
                        {
                            "op": "update",
                            "rel_path": pb,
                            "expected_sha256": sb,
                            "merge_into_rel_path": null,
                            "title": "Database Storage Choice",
                            "index_summary": "Decided on SQLite FTS5 (previously considered Postgres).",
                            "collections": null,
                            "content": "- [Decided] Use SQLite FTS5 for local storage (supersedes earlier Postgres idea)."
                        },
                        {
                            "op": "merge_archive",
                            "rel_path": pa,
                            "expected_sha256": sa,
                            "merge_into_rel_path": pb,
                            "title": null,
                            "index_summary": null,
                            "collections": null,
                            "content": null
                        }
                    ]
                }),
            ),
            _ => openai_sse_text("Found 1 duplicate merge proposal ready for review."),
        }
    });

    let outcome = run_lint(&store, &config, &turn_id, &attempt, None, "en", |_| {})
        .await
        .unwrap();
    server.join();

    // Prescan must have detected the candidate duplicate pair.
    assert!(!outcome.prescan.candidate_duplicate_pairs.is_empty());
    assert_eq!(outcome.findings.len(), 1);
    let finding = &outcome.findings[0];
    assert!(
        finding.destructive,
        "Merge proposal must be flagged destructive"
    );
    assert_eq!(finding.preview_changes.len(), 2);
    // Pages must remain untouched until user clicks Apply!
    assert!(store.read_wiki(&p_a).is_ok());

    // Simulate an external Finder/Obsidian edit on p_a -> apply_lint_findings MUST block cleanly!
    let abs_a = store.vault_root().join(&p_a);
    let orig_a_bytes = std::fs::read(&abs_a).unwrap();
    std::fs::write(
        &abs_a,
        format!("{}\nExternal note!", String::from_utf8_lossy(&orig_a_bytes)),
    )
    .unwrap();

    let blocked = apply_lint_findings(
        &store,
        &conv_id,
        &turn_id,
        std::slice::from_ref(&finding.id),
        &Uuid::new_v4().to_string(),
    )
    .unwrap();
    assert!(blocked.receipt.is_none());
    assert_eq!(blocked.conflicts.len(), 1);
    assert_eq!(
        blocked.conflicts[0].reason,
        UndoConflictReason::ExternalEdit
    );

    // Restore p_a bytes -> apply succeeds atomically + 1-click undo restores both pages!
    std::fs::write(&abs_a, orig_a_bytes).unwrap();
    let applied = apply_lint_findings(
        &store,
        &conv_id,
        &turn_id,
        std::slice::from_ref(&finding.id),
        &Uuid::new_v4().to_string(),
    )
    .unwrap();
    assert!(applied.conflicts.is_empty());
    let rec = applied.receipt.unwrap();
    assert!(
        store.read_wiki(&p_a).is_err(),
        "Source page should be merged/archived"
    );
    assert!(
        store
            .read_wiki(&p_b)
            .unwrap()
            .body
            .contains("supersedes earlier Postgres")
    );

    let undone = store.undo_op(&rec.op_id).unwrap();
    assert!(undone.receipt.is_some());
    assert!(
        store.read_wiki(&p_a).is_ok(),
        "Undo must restore merged source page"
    );
}

#[tokio::test]
async fn discussion_memory_paused_omits_write_tools_and_context_export_verifies_citations() {
    let (_dir, store) = open_test_vault();
    let rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Create export page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("rust-style".into()),
                title: "Rust Style".into(),
                summary: "Prefer clippy -D warnings.".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Always run cargo clippy with -D warnings.".into(),
            }],
        })
        .unwrap();
    let rel_path = rec.touched_paths[0].clone();
    let sha = store.read_wiki(&rel_path).unwrap().content_sha256;

    // 1. memory_paused omits wiki_write_pages and undo_receipt from tool definitions.
    let conv_id = Uuid::new_v4().to_string();
    store
        .state_db()
        .create_conversation(&conv_id, "Paused chat", None)
        .unwrap();
    let turn_id = Uuid::new_v4().to_string();
    let attempt = Uuid::new_v4().to_string();
    begin_turn(
        &store,
        &turn_id,
        &attempt,
        &conv_id,
        "Quick question",
        &[],
        None,
    )
    .unwrap();

    let (config, reqs, server) = spawn_mock(Provider::OpenaiCompatible, 2, |idx, _| match idx {
        0 => openai_sse_text("Answered in read-only mode."),
        _ => openai_sse_text(r#"["Ask another question", "Summarize rules"]"#),
    });
    run_discussion(
        &store,
        &config,
        &turn_id,
        &attempt,
        "en",
        DiscussionOptions {
            memory_paused: true,
            maintenance_paused: false,
        },
        |_| {},
    )
    .await
    .unwrap();
    server.join();
    let sent_tools: Vec<String> = reqs.lock().unwrap()[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(!sent_tools.iter().any(|n| n == "wiki_write_pages"));
    assert!(!sent_tools.iter().any(|n| n == "undo_receipt"));

    // 2. organize_context_export validates [S1] citations.
    let (exp_config, _exp_reqs, exp_server) = spawn_mock(Provider::OpenaiCompatible, 1, |_, _| {
        MockReply::json_body(json!({
            "id": "cmp_1",
            "object": "chat.completion",
            "created": 1,
            "model": "claude-sonnet-4-5",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": r#"{"body":"- Always run cargo clippy with -D warnings. [S1]"}"#
                },
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 10, "total_tokens": 20}
        }))
    });
    let exported = organize_context_export(
        &store,
        &exp_config,
        &[WikiContextSelection {
            rel_path,
            expected_sha256: sha,
        }],
        "en",
    )
    .await
    .unwrap();
    exp_server.join();
    assert!(exported.brief_markdown.contains("[S1]"));
}

#[tokio::test]
async fn ingest_enforces_anti_shrinkage_existing_collections_and_active_draft_deferral() {
    let (_dir, store) = open_test_vault();
    store
        .save_collection(None, "Notes", "General notes")
        .unwrap();
    let initial_body = "Detailed architecture decision paragraph. ".repeat(30);
    let seeded = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed detailed page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("arch-details".into()),
                title: "Architecture Details".into(),
                summary: "Detailed architecture notes.".into(),
                collections: vec!["notes".into()],
                pinned: false,
                sources: vec![],
                body: initial_body.clone(),
            }],
        })
        .unwrap();
    let page_path = seeded.touched_paths[0].clone();
    let page_sha = store.read_wiki(&page_path).unwrap().content_sha256;

    let raw = capture_user_raw(&store, "Add one small note: target macOS 26 arm64.");
    let pp = page_path.clone();
    let ps = page_sha.clone();
    let full_preserved = format!("{initial_body}\n\n- Target macOS 26 arm64.");

    let (config, _reqs, server) =
        spawn_mock(Provider::OpenaiCompatible, 3, move |idx, req| match idx {
            0 => openai_sse_tool("r0", "wiki_read_pages", json!({"rel_paths": [pp]})),
            1 => openai_sse_tool(
                "shrink",
                "wiki_apply_ingest",
                json!({
                    "summary": "Shortened summary",
                    "ops": [{
                        "op": "update",
                        "rel_path": pp,
                        "expected_sha256": ps,
                        "title": "Architecture Details",
                        "index_summary": "Target macOS 26 arm64.",
                        "collections": ["notes"],
                        "content": "Target macOS 26 arm64."
                    }]
                }),
            ),
            _ => {
                let last = req["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                assert!(last.contains("Preserve unaffected sections verbatim"));
                openai_sse_tool(
                    "repaired",
                    "wiki_apply_ingest",
                    json!({
                        "summary": "Added macOS target preserving prior details",
                        "ops": [{
                            "op": "update",
                            "rel_path": pp,
                            "expected_sha256": ps,
                            "title": "Architecture Details",
                            "index_summary": "Architecture details + macOS 26 arm64.",
                            "collections": ["notes"],
                            "content": full_preserved
                        }]
                    }),
                )
            }
        });

    let out = run_ingest(
        &store,
        &config,
        std::slice::from_ref(&raw.raw_id),
        None,
        "en",
    )
    .await
    .unwrap();
    server.join();
    assert_eq!(out.status, IngestStatus::Compiled);

    // Active editor draft on target page defers ingest cleanly without recording compile_failed.
    let updated_sha = store.read_wiki(&page_path).unwrap().content_sha256;
    store
        .state_db()
        .save_draft(&format!("wiki:{page_path}"), r#"{"body":"editing"}"#)
        .unwrap();
    let raw_draft = capture_user_raw(&store, "Another note while editor draft is open.");
    let pp2 = page_path.clone();
    let (config_d, _reqs_d, server_d) =
        spawn_mock(Provider::OpenaiCompatible, 2, move |idx, _| match idx {
            0 => openai_sse_tool("dr0", "wiki_read_pages", json!({"rel_paths": [pp2]})),
            _ => openai_sse_tool(
                "dr1",
                "wiki_apply_ingest",
                json!({
                    "summary": "Append while draft active",
                    "ops": [{
                        "op": "append",
                        "rel_path": pp2,
                        "expected_sha256": updated_sha,
                        "title": "Architecture Details",
                        "index_summary": null,
                        "collections": null,
                        "content": "- Extra note"
                    }]
                }),
            ),
        });

    let deferred = run_ingest(
        &store,
        &config_d,
        std::slice::from_ref(&raw_draft.raw_id),
        None,
        "en",
    )
    .await
    .unwrap();
    server_d.join();
    assert_eq!(deferred.status, IngestStatus::DeferredForDraft);
    assert_eq!(
        store.read_raw(&raw_draft.raw_id).unwrap().status,
        RawCompileStatus::Pending
    );
}

#[tokio::test]
async fn batch_ingest_honors_cancellation_and_discussion_generates_title() {
    let (_dir, store) = open_test_vault();
    let r1 = capture_user_raw(&store, "Note one about biking.");
    let r2 = capture_user_raw(&store, "Note two about hiking.");
    let r3 = capture_user_raw(&store, "Note three about cooking.");
    let r4 = capture_user_raw(&store, "Note four about reading.");

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_cb = cancel.clone();
    let (config, _reqs, server) = spawn_mock(Provider::OpenaiCompatible, 1, |_, _| {
        openai_sse_tool(
            "b1",
            "wiki_apply_ingest",
            json!({
                "summary": "Created hobbies page",
                "ops": [{
                    "op": "create",
                    "rel_path": null,
                    "expected_sha256": null,
                    "title": "Hobbies",
                    "index_summary": "Biking, hiking, and cooking.",
                    "collections": [],
                    "content": "- Biking\n- Hiking\n- Cooking"
                }]
            }),
        )
    });

    let batch_out = run_batch_ingest(
        &store,
        &config,
        &[
            r1.raw_id.clone(),
            r2.raw_id.clone(),
            r3.raw_id.clone(),
            r4.raw_id.clone(),
        ],
        "en",
        Some(cancel),
        move |_| {
            cancel_cb.store(true, Ordering::Relaxed);
        },
    )
    .await;
    server.join();
    assert!(batch_out.cancelled);
    assert_eq!(batch_out.compiled_count, 3);
    assert_eq!(batch_out.remaining_raw_ids, vec![r4.raw_id.clone()]);
    assert_eq!(
        store.read_raw(&r4.raw_id).unwrap().status,
        RawCompileStatus::Pending
    );

    // Also verify `generate_title` updates `conversations.title` once.
    let conv_id = Uuid::new_v4().to_string();
    store
        .state_db()
        .create_conversation(&conv_id, "Untitled", None)
        .unwrap();
    let turn_id = Uuid::new_v4().to_string();
    let attempt = Uuid::new_v4().to_string();
    begin_turn(
        &store,
        &turn_id,
        &attempt,
        &conv_id,
        "Help me plan my weekend mountain bike route",
        &[],
        None,
    )
    .unwrap();
    let (t_config, _t_reqs, t_server) = spawn_mock(Provider::OpenaiCompatible, 1, |_, _| {
        openai_sse_text("Weekend Mountain Bike Route Plan")
    });
    assert!(generate_title(&store, &t_config, &turn_id).await.unwrap());
    t_server.join();
    let convs = store.state_db().list_conversations(10).unwrap();
    let conv = convs.into_iter().find(|c| c.id == conv_id).unwrap();
    assert_eq!(conv.title, "Weekend Mountain Bike Route Plan");
    assert!(conv.title_generated);
}

#[tokio::test]
async fn wiki_write_pages_validation_failure_leaves_zero_orphan_raws() {
    let (_dir, store) = open_test_vault();
    let seeded = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("plans".into()),
                title: "Plans".into(),
                summary: "Plans".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Initial plan.".into(),
            }],
        })
        .unwrap();
    let path = seeded.touched_paths[0].clone();
    let sha = store.read_wiki(&path).unwrap().content_sha256;

    let conv_id = Uuid::new_v4().to_string();
    store
        .state_db()
        .create_conversation(&conv_id, "No orphans", None)
        .unwrap();
    let turn_id = Uuid::new_v4().to_string();
    let attempt = Uuid::new_v4().to_string();
    let exec = begin_turn(
        &store,
        &turn_id,
        &attempt,
        &conv_id,
        "Remember we launch on Friday.",
        &[],
        None,
    )
    .unwrap();
    let umsg = exec.user_message_id.clone();

    // Model attempts to update `plans.md` WITHOUT calling `wiki_read_pages` first!
    // Validation must fail BEFORE writing `source_message_ids` into `raw/`.
    let (config, _reqs, server) =
        spawn_mock(Provider::OpenaiCompatible, 3, move |idx, req| match idx {
            0 => openai_sse_tool(
                "blind_write",
                "wiki_write_pages",
                json!({
                    "summary": "Blind update without full read",
                    "source_message_ids": [umsg],
                    "ops": [{
                        "op": "update",
                        "rel_path": path,
                        "expected_sha256": sha,
                        "merge_into_rel_path": null,
                        "title": "Plans",
                        "index_summary": "Launch Friday",
                        "collections": null,
                        "content": "We launch on Friday."
                    }]
                }),
            ),
            1 => {
                let last = req["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                assert!(last.contains("not read before update"));
                openai_sse_text("Could not update without reading the page first.")
            }
            _ => openai_sse_text(r#"["Read Plans first", "Try saving again"]"#),
        });

    run_discussion(
        &store,
        &config,
        &turn_id,
        &attempt,
        "en",
        DiscussionOptions::default(),
        |_| {},
    )
    .await
    .unwrap();
    server.join();

    // ZERO orphaned raw files created!
    let raws = store
        .list_raw(&RawListQuery {
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        raws.total, 0,
        "Failed wiki_write_pages must leave zero orphan raw files"
    );
}

#[tokio::test]
async fn ingest_mark_raw_only_marks_only_requested_subset_in_coalesced_batch() {
    let (_dir, store) = open_test_vault();
    let real_note = capture_user_raw(&store, "Decided to use Rust 2024 edition for Memivy.");
    let noise_note = capture_user_raw(&store, "test 123 ignore me");

    let noise_path = noise_note.rel_path.clone();
    let (config, _reqs, server) =
        spawn_mock(Provider::OpenaiCompatible, 2, move |idx, req| match idx {
            0 => openai_sse_tool(
                "skip_noise",
                "wiki_mark_raw_only",
                json!({
                    "raw_paths": [noise_path],
                    "reason": "Pure test noise"
                }),
            ),
            _ => {
                let last = req["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap();
                assert!(last.contains("raw_only_partial"));
                openai_sse_tool(
                    "compile_real",
                    "wiki_apply_ingest",
                    json!({
                        "summary": "Recorded Rust 2024 edition decision",
                        "ops": [{
                            "op": "create",
                            "rel_path": null,
                            "expected_sha256": null,
                            "title": "Rust Toolchain",
                            "index_summary": "Use Rust 2024 edition for Memivy.",
                            "collections": [],
                            "content": "- [Decided] Use Rust 2024 edition for Memivy."
                        }]
                    }),
                )
            }
        });

    let out = run_ingest(
        &store,
        &config,
        &[real_note.raw_id.clone(), noise_note.raw_id.clone()],
        None,
        "en",
    )
    .await
    .unwrap();
    server.join();

    assert_eq!(out.status, IngestStatus::Compiled);
    assert_eq!(out.raw_ids, vec![real_note.raw_id.clone()]);
    assert_eq!(out.raw_only_ids, vec![noise_note.raw_id.clone()]);
    assert_eq!(
        store.read_raw(&noise_note.raw_id).unwrap().status,
        RawCompileStatus::RawOnly
    );
    assert_eq!(
        store.read_raw(&real_note.raw_id).unwrap().status,
        RawCompileStatus::Compiled
    );
    let created_path = &out.receipt.unwrap().touched_paths[0];
    let page = store.read_wiki(created_path).unwrap();
    let source_ids: Vec<&str> = page.sources.iter().map(|s| s.raw_id.as_str()).collect();
    assert_eq!(source_ids, vec![real_note.raw_id.as_str()]);
}

#[tokio::test]
async fn retry_turn_blocks_processing_and_undone_and_refreshes_non_anthropic_prompt() {
    let (_dir, store) = open_test_vault();
    let conv_id = Uuid::new_v4().to_string();
    store
        .state_db()
        .create_conversation(&conv_id, "Retry guard", None)
        .unwrap();
    let turn_id = Uuid::new_v4().to_string();
    let attempt1 = Uuid::new_v4().to_string();
    begin_turn(
        &store,
        &turn_id,
        &attempt1,
        &conv_id,
        "Check retry",
        &[],
        None,
    )
    .unwrap();

    // 1. Cannot hijack an actively processing turn.
    assert_eq!(
        retry_turn(&store, &turn_id, &Uuid::new_v4().to_string()).unwrap_err(),
        VaultError::Conflict
    );

    // 2. Fail the first OpenAI-compatible attempt (persisting initial checkpoint without pause).
    let (fail_cfg, _reqs1, srv1) =
        spawn_mock(Provider::OpenaiCompatible, 1, |_, _| MockReply::status(503));
    let _ = run_discussion(
        &store,
        &fail_cfg,
        &turn_id,
        &attempt1,
        "en",
        DiscussionOptions::default(),
        |_| {},
    )
    .await
    .unwrap_err();
    srv1.join();
    stop_turn(&store, &turn_id, &attempt1, "failed", Some("network")).unwrap();

    // 3. Retry with `memory_paused: true` -> non-Anthropic system message MUST be refreshed!
    let attempt2 = Uuid::new_v4().to_string();
    retry_turn(&store, &turn_id, &attempt2).unwrap();
    let (ok_cfg, reqs2, srv2) = spawn_mock(Provider::OpenaiCompatible, 2, |idx, _| match idx {
        0 => openai_sse_text("Answered after retry."),
        _ => openai_sse_text(r#"["Next step", "Check notes"]"#),
    });
    run_discussion(
        &store,
        &ok_cfg,
        &turn_id,
        &attempt2,
        "en",
        DiscussionOptions {
            memory_paused: true,
            maintenance_paused: false,
        },
        |_| {},
    )
    .await
    .unwrap();
    srv2.join();
    let sys_prompt = reqs2.lock().unwrap()[0]["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        sys_prompt.contains("Memory updates are PAUSED"),
        "Non-Anthropic retry must refresh system prompt options"
    );
    assert!(
        sys_prompt.contains("## Vault Catalog (index.md)"),
        "Non-Anthropic retry must preserve cached index.md suffix"
    );

    // 4. Turn whose committed ops were undone cannot be retried.
    let undone_turn = Uuid::new_v4().to_string();
    let u_attempt = Uuid::new_v4().to_string();
    begin_turn(
        &store,
        &undone_turn,
        &u_attempt,
        &conv_id,
        "Save X",
        &[],
        None,
    )
    .unwrap();
    let rec = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: Some(undone_turn.clone()),
            actor: OpActor::Ai,
            action: OpAction::Discussion,
            summary: "Create X".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("x-note".into()),
                title: "X".into(),
                summary: "X".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "X".into(),
            }],
        })
        .unwrap();
    store.undo_op(&rec.op_id).unwrap();
    stop_turn(
        &store,
        &undone_turn,
        &u_attempt,
        "cancelled",
        Some("changes_undone"),
    )
    .unwrap();
    assert_eq!(
        retry_turn(&store, &undone_turn, &Uuid::new_v4().to_string()).unwrap_err(),
        VaultError::Conflict
    );
}

#[tokio::test]
async fn icloud_evicted_citation_stays_available_and_lint_apply_is_idempotent() {
    let (_dir, store) = open_test_vault();
    let seeded = store
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed cloud page".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("cloud-note".into()),
                title: "Cloud Note".into(),
                summary: "Synced to iCloud".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Synced note body.".into(),
            }],
        })
        .unwrap();
    let path = seeded.touched_paths[0].clone();
    let detail = store.read_wiki(&path).unwrap();
    let pid = detail.record_key.id.clone();

    let conv_id = Uuid::new_v4().to_string();
    store
        .state_db()
        .create_conversation(&conv_id, "Cloud citation", None)
        .unwrap();
    let turn_id = Uuid::new_v4().to_string();
    let attempt = Uuid::new_v4().to_string();
    begin_turn(
        &store,
        &turn_id,
        &attempt,
        &conv_id,
        "Read cloud note",
        &[],
        None,
    )
    .unwrap();

    let p_clone = path.clone();
    let pid_clone = pid.clone();
    let (cfg, _reqs, srv) = spawn_mock(Provider::OpenaiCompatible, 3, move |idx, _| match idx {
        0 => openai_sse_tool(
            "read_cloud",
            "wiki_read_pages",
            json!({"rel_paths": [p_clone], "start_char": 0, "max_total_chars": 8000}),
        ),
        1 => openai_sse_text(&format!("See [Cloud Note](memivy://wiki/{pid_clone}).")),
        _ => openai_sse_text(r#"["Check more", "Done"]"#),
    });
    run_discussion(
        &store,
        &cfg,
        &turn_id,
        &attempt,
        "en",
        DiscussionOptions::default(),
        |_| {},
    )
    .await
    .unwrap();
    srv.join();

    // Evict the file to a legacy `.cloud-note.md.icloud` stub!
    let abs = store.vault_root().join(&path);
    std::fs::remove_file(&abs).unwrap();
    std::fs::write(
        store.vault_root().join("wiki/.cloud-note.md.icloud"),
        b"stub",
    )
    .unwrap();

    // Citation must stay `available: true` (NOT mislabeled as deleted)!
    let rich = conversation_messages_rich(&store, &conv_id).unwrap();
    let assistant = rich.iter().find(|m| m.role == "assistant").unwrap();
    assert_eq!(assistant.citations.len(), 1);
    assert!(
        assistant.citations[0].available,
        "iCloud evicted citation must not be mislabeled unavailable/deleted"
    );
    assert_eq!(
        assistant.citations[0].rel_path.as_deref(),
        Some(path.as_str())
    );

    // Also verify sequential partial `apply_lint_findings` preserves sibling finding statuses
    // via atomic BEGIN IMMEDIATE RMW and supports idempotent replay on identical `request_id`.
    let (_ldir, lstore) = open_test_vault();
    let p1 = lstore
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed A".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("alpha".into()),
                title: "Alpha".into(),
                summary: "Alpha".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Alpha old content.".into(),
            }],
        })
        .unwrap()
        .touched_paths[0]
        .clone();
    let p2 = lstore
        .apply_ops(&CommitOpsRequest {
            request_id: Uuid::new_v4().to_string(),
            batch_id: None,
            turn_id: None,
            actor: OpActor::User,
            action: OpAction::Edit,
            summary: "Seed B".into(),
            raw_ids: vec![],
            consume_draft_key: None,
            ops: vec![WikiMutationOp::Create {
                slug_hint: Some("beta".into()),
                title: "Beta".into(),
                summary: "Beta".into(),
                collections: vec![],
                pinned: false,
                sources: vec![],
                body: "Beta old content.".into(),
            }],
        })
        .unwrap()
        .touched_paths[0]
        .clone();
    let sha1 = lstore.read_wiki(&p1).unwrap().content_sha256;
    let sha2 = lstore.read_wiki(&p2).unwrap().content_sha256;
    let lconv = Uuid::new_v4().to_string();
    lstore
        .state_db()
        .create_conversation(&lconv, "Lint RMW", None)
        .unwrap();
    let lturn = Uuid::new_v4().to_string();
    let lattempt = Uuid::new_v4().to_string();
    begin_turn(&lstore, &lturn, &lattempt, &lconv, "Run lint", &[], None).unwrap();

    let (p1_c, p2_c) = (p1.clone(), p2.clone());
    let (lcfg, _lreqs, lsrv) = spawn_mock(Provider::OpenaiCompatible, 4, move |idx, _| match idx {
        0 => openai_sse_tool(
            "lr",
            "wiki_read_pages",
            json!({"rel_paths": [p1_c, p2_c], "start_char": 0, "max_total_chars": 8000}),
        ),
        1 => openai_sse_tool(
            "lf1",
            "lint_propose_finding",
            json!({
                "kind": "stale",
                "severity": "low",
                "title": "Refresh Alpha",
                "explanation": "Clarify Alpha wording",
                "evidence_raw_paths": [],
                "resolution_mode": "proposed_ops",
                "ops": [{
                    "op": "update",
                    "rel_path": p1_c,
                    "expected_sha256": sha1,
                    "merge_into_rel_path": null,
                    "title": "Alpha",
                    "index_summary": "Alpha refreshed",
                    "collections": null,
                    "content": "Alpha refreshed content."
                }]
            }),
        ),
        2 => openai_sse_tool(
            "lf2",
            "lint_propose_finding",
            json!({
                "kind": "stale",
                "severity": "low",
                "title": "Refresh Beta",
                "explanation": "Clarify Beta wording",
                "evidence_raw_paths": [],
                "resolution_mode": "proposed_ops",
                "ops": [{
                    "op": "update",
                    "rel_path": p2_c,
                    "expected_sha256": sha2,
                    "merge_into_rel_path": null,
                    "title": "Beta",
                    "index_summary": "Beta refreshed",
                    "collections": null,
                    "content": "Beta refreshed content."
                }]
            }),
        ),
        _ => openai_sse_text("Proposed two independent lint refreshes."),
    });
    let lout = run_lint(&lstore, &lcfg, &lturn, &lattempt, None, "en", |_| {})
        .await
        .unwrap();
    lsrv.join();
    assert_eq!(lout.findings.len(), 2);
    let f1_id = lout.findings[0].id.clone();
    let f2_id = lout.findings[1].id.clone();

    let req1 = Uuid::new_v4().to_string();
    let res1 =
        apply_lint_findings(&lstore, &lconv, &lturn, std::slice::from_ref(&f1_id), &req1).unwrap();
    let receipt1 = res1.receipt.expect("first apply must commit");
    // Replaying exact `request_id` is idempotent and returns the same op_id.
    let replay1 =
        apply_lint_findings(&lstore, &lconv, &lturn, std::slice::from_ref(&f1_id), &req1).unwrap();
    assert_eq!(replay1.receipt.unwrap().op_id, receipt1.op_id);

    // Applying second finding independently marks both Applied without clobbering finding 1.
    let req2 = Uuid::new_v4().to_string();
    let res2 =
        apply_lint_findings(&lstore, &lconv, &lturn, std::slice::from_ref(&f2_id), &req2).unwrap();
    assert!(res2.receipt.is_some());

    let msgs = conversation_messages_rich(&lstore, &lconv).unwrap();
    let lmsg = msgs.iter().find(|m| m.role == "assistant").unwrap();
    assert_eq!(lmsg.lint_findings.len(), 2);
    assert!(
        lmsg.lint_findings
            .iter()
            .all(|f| f.status == LintFindingStatus::Applied),
        "Both lint findings must persist Applied status after sequential applies"
    );
}

#[tokio::test]
async fn discussion_focus_block_resolves_imported_raw_files_with_citation_and_authorship() {
    let (_dir, store) = open_test_vault();
    let imported = store
        .import_files(&ImportFilesRequest {
            request_id: Uuid::new_v4().to_string(),
            files: vec![ImportFileItem {
                file_name: "design-spec.md".into(),
                text: "External draft: target latency under 40ms on Apple Silicon.".into(),
            }],
        })
        .unwrap();
    let raw_id = imported.items[0].raw_id.clone();
    let raw_rel = imported.items[0].rel_path.clone();

    let conv_id = Uuid::new_v4().to_string();
    store
        .state_db()
        .create_conversation(&conv_id, "Organize import", None)
        .unwrap();
    let turn_id = Uuid::new_v4().to_string();
    let attempt = Uuid::new_v4().to_string();
    begin_turn(
        &store,
        &turn_id,
        &attempt,
        &conv_id,
        "Summarize this imported file.",
        std::slice::from_ref(&raw_rel),
        None,
    )
    .unwrap();

    let rid = raw_id.clone();
    let (config, reqs, server) =
        spawn_mock(Provider::OpenaiCompatible, 2, move |idx, _| match idx {
            0 => openai_sse_text(&format!(
                "The imported draft notes a 40ms target ([design-spec.md](memivy://raw/{rid}))."
            )),
            _ => openai_sse_text(r#"["Save as a wiki page"]"#),
        });

    run_discussion(
        &store,
        &config,
        &turn_id,
        &attempt,
        "en",
        DiscussionOptions::default(),
        |_| {},
    )
    .await
    .unwrap();
    server.join();

    // Verify Block 3 user payload included the full focused raw note (not `unavailable: true`).
    let first_req = &reqs.lock().unwrap()[0];
    let user_text = first_req["messages"][1]["content"].as_str().unwrap();
    let payload: Value = serde_json::from_str(user_text).unwrap();
    let focused = payload["focus_context"]["focused_pages"]
        .as_array()
        .unwrap();
    assert_eq!(focused.len(), 1, "focused raw must appear in focused_pages");
    assert_eq!(focused[0]["kind"], "raw");
    assert_eq!(focused[0]["raw_id"], raw_id);
    assert_eq!(focused[0]["rel_path"], raw_rel);
    assert_eq!(focused[0]["citation_url"], format!("memivy://raw/{raw_id}"));
    assert_eq!(focused[0]["origin"], "imported");
    assert_eq!(focused[0]["authorship"], "imported_unknown");
    assert_eq!(focused[0]["has_imported"], true);
    assert_eq!(focused[0]["raw_read_ok"], true);
    assert!(
        focused[0]["body"]
            .as_str()
            .unwrap()
            .contains("target latency under 40ms")
    );
    assert!(
        payload["focus_context"]["omitted_pages"]
            .as_array()
            .unwrap()
            .is_empty(),
        "focused raw must not be marked unavailable"
    );

    // And the assistant's citation to the focused raw file is bound cleanly!
    let msgs = conversation_messages_rich(&store, &conv_id).unwrap();
    let assistant = msgs.iter().find(|m| m.role == "assistant").unwrap();
    assert_eq!(assistant.citations.len(), 1);
    assert_eq!(assistant.citations[0].kind, RecordKind::Raw);
    assert_eq!(assistant.citations[0].target_id, raw_id);
    assert!(assistant.citations[0].available);
}
