//! Loop C — Lint (理): User-triggered Wiki Health Check ("整理体检").
//!
//! Phase 1 (0 tokens, <50ms): deterministic structural pre-scan (index drift repair,
//! uncompiled raw count, bloated pages >6,000 chars, stale tentative pages >90d,
//! candidate duplicate pairs via title/summary Jaccard, broken raw refs).
//! Phase 2 (bounded AI audit): incremental `lint_propose_finding` tool calls (max 5/run,
//! mandatory `raw_read` before proposing contradiction fixes, `ask_user` when ambiguous)
//! persisted on the Lint discussion turn so UI renders inline checkboxes + expandable diffs.
//! Phase 3 (`apply_lint_findings`): re-verifies every target `expected_sha256` & active draft,
//! commits ONE atomic 2PC batch via `VaultStore::apply_staged_ops`, or returns structured conflicts.
use super::{
    APPEND_MAX_PAGE_CHARS, AgentFailure, DiscussionUpdate, MAX_LINT_FINDINGS, MAX_LINT_STEPS,
    build_system_messages, discussion::extract_used_citations, protocol, state, tools,
};
use crate::{
    fs_util::{is_dataless, is_path_evicted_in_icloud, normalize_rel_path, sha256_hex},
    model::{
        LlmBackend, Message, ProbeError,
        cli::{self, CliPriority, CliStreamEvent},
        mcp_bridge::{McpToolOutcome, ToolExecutor},
    },
    vault::{
        ChangeEntry, CommitOpsRequest, OpAction, OpActor, OpReceipt, RawCompileStatus,
        RawListQuery, UndoConflict, UndoConflictReason, VaultError, VaultStore, WikiMutationOp,
        layout, state_db::now_ms,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;

const LINT_WIRE_BUDGET: usize = 48_000;
const LINT_TIMEOUT: Duration = Duration::from_secs(180);
const STALE_DAYS_MS: i64 = 90 * 24 * 60 * 60 * 1000;
const DUPLICATE_JACCARD_THRESHOLD: f64 = 0.45;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LintFindingKind {
    Duplicate,
    Contradiction,
    Bloated,
    Stale,
    Uncompiled,
}

impl LintFindingKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "duplicate" => Some(Self::Duplicate),
            "contradiction" => Some(Self::Contradiction),
            "bloated" => Some(Self::Bloated),
            "stale" => Some(Self::Stale),
            "uncompiled" => Some(Self::Uncompiled),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LintSeverity {
    High,
    Medium,
    Low,
}

impl LintSeverity {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LintResolutionMode {
    ProposedOps,
    AskUser,
}

impl LintResolutionMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "proposed_ops" => Some(Self::ProposedOps),
            "ask_user" => Some(Self::AskUser),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LintFindingStatus {
    Pending,
    Applied,
    Dismissed,
}

/// UI-facing Lint proposal (matches `src/workspace/api.ts` `LintFinding` field-for-field).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LintFinding {
    pub id: String,
    pub kind: LintFindingKind,
    pub severity: LintSeverity,
    pub title: String,
    pub explanation: String,
    pub affected_paths: Vec<String>,
    pub evidence_raw_ids: Vec<String>,
    pub resolution_mode: LintResolutionMode,
    pub destructive: bool,
    pub preview_changes: Vec<ChangeEntry>,
    pub status: LintFindingStatus,
}

/// Stored representation in `turns.lint_findings_json` keeping staged ops alongside UI preview.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredLintFinding {
    pub finding: LintFinding,
    pub staged_ops: Vec<WikiMutationOp>,
    /// Timestamp when the finding was staged (for internal-vs-external conflict classification).
    pub staged_at_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LintTurnPayload {
    pub findings: Vec<StoredLintFinding>,
    pub has_more: bool,
}

impl LintTurnPayload {
    pub fn public_findings(&self) -> Vec<LintFinding> {
        self.findings.iter().map(|s| s.finding.clone()).collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LintPreScan {
    pub index_repaired: bool,
    pub active_wiki_count: usize,
    pub pending_raw_count: usize,
    pub compile_failed_raw_count: usize,
    pub pending_raw_sample: Vec<Value>,
    pub bloated_pages: Vec<Value>,
    pub stale_tentative_pages: Vec<Value>,
    pub candidate_duplicate_pairs: Vec<Value>,
    pub broken_source_pages: Vec<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LintRunOutcome {
    pub prescan: LintPreScan,
    pub findings: Vec<LintFinding>,
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LintApplyResult {
    pub receipt: Option<OpReceipt>,
    pub conflicts: Vec<UndoConflict>,
}

/// Phase 1 (0 tokens, <50ms): deterministic structural pre-scan and free `index.md` repair.
pub fn prescan_vault(
    store: &VaultStore,
    collection_id: Option<&str>,
) -> crate::vault::Result<LintPreScan> {
    let index_repaired = store.regenerate_index_if_changed()?;
    let pending_page = store.list_raw(&RawListQuery {
        status: Some(RawCompileStatus::Pending),
        limit: 10,
        ..Default::default()
    })?;
    let failed_page = store.list_raw(&RawListQuery {
        status: Some(RawCompileStatus::CompileFailed),
        limit: 10,
        ..Default::default()
    })?;

    let all_pages = store.cache_db().index_page_entries()?;
    let scoped_paths: Vec<String> = all_pages
        .into_iter()
        .filter(|e| match collection_id {
            None => true,
            Some("uncategorized") => e.collections.is_empty(),
            Some(cid) => e.collections.iter().any(|c| c == cid),
        })
        .map(|e| e.rel_path)
        .collect();

    let now = now_ms();
    let mut bloated_pages = Vec::new();
    let mut stale_tentative_pages = Vec::new();
    let mut broken_source_pages = Vec::new();
    let mut token_sets: Vec<(String, String, HashSet<String>, HashSet<String>)> = Vec::new();

    for rel_path in &scoped_paths {
        let Ok(detail) = store.read_wiki(rel_path) else {
            continue;
        };
        let char_count = detail.body.chars().count();
        if char_count > APPEND_MAX_PAGE_CHARS {
            bloated_pages.push(json!({
                "rel_path": detail.record_key.rel_path,
                "title": detail.title,
                "chars": char_count
            }));
        }
        if now.saturating_sub(detail.updated_at) > STALE_DAYS_MS
            && contains_tentative_marker(&detail.body)
        {
            stale_tentative_pages.push(json!({
                "rel_path": detail.record_key.rel_path,
                "title": detail.title,
                "updated_at_ms": detail.updated_at
            }));
        }
        let missing_sources: Vec<&str> = detail
            .sources
            .iter()
            .filter(|s| !s.available)
            .map(|s| s.raw_path.as_str())
            .collect();
        if !missing_sources.is_empty() {
            broken_source_pages.push(json!({
                "rel_path": detail.record_key.rel_path,
                "title": detail.title,
                "missing_sources": missing_sources
            }));
        }
        let title_tokens = lexical_tokens(&detail.title);
        let combined_tokens = lexical_tokens(&format!("{} {}", detail.title, detail.summary));
        if !title_tokens.is_empty() || !combined_tokens.is_empty() {
            token_sets.push((
                detail.record_key.rel_path,
                detail.title,
                title_tokens,
                combined_tokens,
            ));
        }
    }

    // Candidate duplicate pairs via lightweight token Jaccard overlap (bounded top 10).
    let mut scored_pairs: Vec<(f64, Value)> = Vec::new();
    let cap = token_sets.len().min(300);
    for i in 0..cap {
        for j in (i + 1)..cap {
            let title_score = jaccard(&token_sets[i].2, &token_sets[j].2);
            let combined_score = jaccard(&token_sets[i].3, &token_sets[j].3);
            let score = title_score.max(combined_score);
            if score >= DUPLICATE_JACCARD_THRESHOLD {
                scored_pairs.push((
                    score,
                    json!({
                        "a": {"rel_path": token_sets[i].0, "title": token_sets[i].1},
                        "b": {"rel_path": token_sets[j].0, "title": token_sets[j].1},
                        "overlap": (score * 100.0).round() / 100.0
                    }),
                ));
            }
        }
    }
    scored_pairs.sort_by(|a, b| b.0.total_cmp(&a.0));
    let candidate_duplicate_pairs: Vec<Value> =
        scored_pairs.into_iter().take(10).map(|(_, v)| v).collect();

    let pending_raw_sample: Vec<Value> = pending_page
        .items
        .into_iter()
        .take(5)
        .map(|r| {
            json!({
                "raw_id": r.raw_id,
                "raw_path": r.record_key.rel_path,
                "title": r.title,
                "snippet": r.snippet
            })
        })
        .collect();

    Ok(LintPreScan {
        index_repaired,
        active_wiki_count: scoped_paths.len(),
        pending_raw_count: pending_page.pending_count,
        compile_failed_raw_count: failed_page.total,
        pending_raw_sample,
        bloated_pages,
        stale_tentative_pages,
        candidate_duplicate_pairs,
        broken_source_pages,
    })
}

/// Phase 1 + Phase 2: run a bounded user-triggered Lint audit inside an active Lint discussion turn.
pub async fn run_lint(
    store: &VaultStore,
    backend: &LlmBackend,
    turn_id: &str,
    attempt_id: &str,
    collection_id: Option<&str>,
    language: &str,
    mut on_update: impl FnMut(DiscussionUpdate),
) -> Result<LintRunOutcome, AgentFailure> {
    let execution = state::turn_execution(store, turn_id).map_err(AgentFailure::from)?;
    if execution.state != "processing" || execution.attempt_id != attempt_id {
        return Err(AgentFailure::InvalidAnswer);
    }

    // Phase 1: deterministic 0-token pre-scan.
    state::set_turn_progress(store, turn_id, attempt_id, Some("scanning_index"))
        .map_err(AgentFailure::from)?;
    on_update(DiscussionUpdate {
        vault_changed: false,
    });
    let prescan = prescan_vault(store, collection_id).map_err(AgentFailure::from)?;

    // Phase 2: bounded semantic audit.
    state::set_turn_progress(store, turn_id, attempt_id, Some("checking_consistency"))
        .map_err(AgentFailure::from)?;
    on_update(DiscussionUpdate {
        vault_changed: false,
    });

    let catalog_block = match collection_id {
        Some(cid) => {
            let sub = store
                .read_sub_index(cid)
                .or_else(|_| store.read_index())
                .map_err(AgentFailure::from)?;
            format!("## Scoped Vault Catalog (`{cid}`)\n{sub}")
        }
        None => {
            let idx = store.read_index().map_err(AgentFailure::from)?;
            format!("## Vault Catalog (index.md)\n{idx}")
        }
    };

    let defs = tools::lint_tool_definitions();
    let instruction = lint_instruction(language);
    let user_payload = json!({
        "scope_collection_id": collection_id,
        "current_time_ms": now_ms(),
        "deterministic_prescan": prescan,
        "max_findings": MAX_LINT_FINDINGS,
        "request": execution.input_text
    })
    .to_string();

    let (mut payload, final_evidence) = match backend {
        LlmBackend::Api(config) => {
            let initial_protocol = if execution.protocol.is_empty() {
                if !execution.text.is_empty()
                    || state::load_turn_lint_payload(store, turn_id)
                        .ok()
                        .flatten()
                        .is_some()
                {
                    state::reset_turn_for_cli_retry(store, turn_id, attempt_id, true)
                        .map_err(AgentFailure::from)?;
                }
                let mut msgs = build_system_messages(config.provider, &instruction, &catalog_block);
                msgs.push(Message::user(user_payload));
                let encoded: Vec<Value> = msgs
                    .into_iter()
                    .map(|m| serde_json::to_value(protocol::Checkpoint::from(m)).unwrap())
                    .collect();
                state::checkpoint_turn_protocol(store, turn_id, attempt_id, &encoded)
                    .map_err(AgentFailure::from)?;
                encoded
            } else {
                execution.protocol.clone()
            };

            let mut latest_protocol = initial_protocol.clone();
            let mut payload = state::load_turn_lint_payload(store, turn_id)
                .ok()
                .flatten()
                .map(|(_, p)| p)
                .unwrap_or_default();

            let final_protocol = protocol::run_tool_loop(
                config,
                initial_protocol,
                &defs,
                protocol::LoopConfig {
                    max_steps: MAX_LINT_STEPS,
                    timeout: LINT_TIMEOUT,
                    max_wire_bytes: LINT_WIRE_BUDGET,
                },
                |event| {
                    match event {
                        protocol::LoopEvent::Text(delta) => {
                            state::append_turn_text(store, turn_id, attempt_id, delta)
                                .map_err(|_| ProbeError::InvalidResponse)?;
                            on_update(DiscussionUpdate {
                                vault_changed: false,
                            });
                        }
                        protocol::LoopEvent::Checkpoint(cp) => {
                            latest_protocol = cp.to_vec();
                            state::checkpoint_turn_protocol(store, turn_id, attempt_id, cp)
                                .map_err(|_| ProbeError::TooLarge)?;
                        }
                        protocol::LoopEvent::BeforeRequest(_) => {
                            let db = store
                                .state_db()
                                .connect()
                                .map_err(|_| ProbeError::InvalidResponse)?;
                            state::turn_fence(&db, turn_id, attempt_id)
                                .map_err(|_| ProbeError::InvalidResponse)?;
                        }
                        protocol::LoopEvent::Tool(call) => {
                            let staged = state::stage_turn_operation(
                                store,
                                turn_id,
                                attempt_id,
                                call.id.as_str(),
                                &call.function.name,
                                &call.function.arguments,
                            )
                            .map_err(|_| ProbeError::InvalidResponse)?;
                            if let Some(existing) = staged.result {
                                return Ok(protocol::LoopReply::Tool(existing));
                            }

                            let mut evidence =
                                protocol::TurnEvidenceTracker::from_protocol_for_call(
                                    &latest_protocol,
                                    call.id.as_str(),
                                );
                            let value = execute_lint_tool(
                                store,
                                turn_id,
                                attempt_id,
                                &call.function.name,
                                &call.function.arguments,
                                &defs,
                                &mut evidence,
                                &mut payload,
                            );

                            state::complete_turn_operation(
                                store,
                                turn_id,
                                attempt_id,
                                &staged.operation_id,
                                &value,
                                None,
                            )
                            .map_err(|_| ProbeError::InvalidResponse)?;
                            on_update(DiscussionUpdate {
                                vault_changed: false,
                            });
                            return Ok(protocol::LoopReply::Tool(value));
                        }
                    }
                    Ok(protocol::LoopReply::Continue)
                },
            )
            .await
            .map_err(AgentFailure::from)?;

            (
                payload,
                protocol::TurnEvidenceTracker::from_protocol_all(&final_protocol),
            )
        }
        LlmBackend::Cli(cli_cfg) => {
            if !execution.text.is_empty()
                || !execution.protocol.is_empty()
                || state::load_turn_lint_payload(store, turn_id)
                    .ok()
                    .flatten()
                    .is_some()
            {
                state::reset_turn_for_cli_retry(store, turn_id, attempt_id, true)
                    .map_err(AgentFailure::from)?;
            }

            let system_prompt = format!("{instruction}\n\n{catalog_block}");
            let shared_state = Arc::new(Mutex::new((
                protocol::TurnEvidenceTracker::default(),
                LintTurnPayload::default(),
            )));
            let cli_cancel = Arc::new(AtomicBool::new(false));

            let store_exec = store.clone();
            let turn_exec = turn_id.to_owned();
            let attempt_exec = attempt_id.to_owned();
            let defs_exec = defs.clone();
            let state_exec = Arc::clone(&shared_state);
            let cancel_exec = Arc::clone(&cli_cancel);

            let executor: ToolExecutor = Arc::new(move |tool_name, args| {
                let fenced = store_exec
                    .state_db()
                    .connect()
                    .and_then(|db| state::turn_fence(&db, &turn_exec, &attempt_exec));
                if fenced.is_err() {
                    cancel_exec.store(true, Ordering::SeqCst);
                    return McpToolOutcome {
                        value: json!({"error": "Turn cancelled"}),
                        stop_turn: true,
                    };
                }
                let call_id = Uuid::new_v4().to_string();
                let Ok(staged) = state::stage_turn_operation(
                    &store_exec,
                    &turn_exec,
                    &attempt_exec,
                    &call_id,
                    tool_name,
                    args,
                ) else {
                    cancel_exec.store(true, Ordering::SeqCst);
                    return McpToolOutcome {
                        value: json!({"error": "Turn cancelled"}),
                        stop_turn: true,
                    };
                };
                let value = {
                    let mut guard = state_exec.lock().unwrap_or_else(|e| e.into_inner());
                    let (evidence, payload) = &mut *guard;
                    execute_lint_tool(
                        &store_exec,
                        &turn_exec,
                        &attempt_exec,
                        tool_name,
                        args,
                        &defs_exec,
                        evidence,
                        payload,
                    )
                };
                if state::complete_turn_operation(
                    &store_exec,
                    &turn_exec,
                    &attempt_exec,
                    &staged.operation_id,
                    &value,
                    None,
                )
                .is_err()
                {
                    cancel_exec.store(true, Ordering::SeqCst);
                }
                McpToolOutcome {
                    value,
                    stop_turn: false,
                }
            });

            let cancel_stream = Arc::clone(&cli_cancel);
            cli::run_cli_agent(
                cli_cfg,
                Some(store.vault_root()),
                CliPriority::Interactive,
                &system_prompt,
                &user_payload,
                defs,
                MAX_LINT_STEPS,
                LINT_TIMEOUT,
                Some(Arc::clone(&cli_cancel)),
                executor,
                |event| match event {
                    CliStreamEvent::Starting => {
                        if state::set_turn_progress(
                            store,
                            turn_id,
                            attempt_id,
                            Some("starting_cli"),
                        )
                        .is_err()
                        {
                            cancel_stream.store(true, Ordering::SeqCst);
                            return;
                        }
                        on_update(DiscussionUpdate {
                            vault_changed: false,
                        });
                    }
                    CliStreamEvent::ToolProgress(tool_name) => {
                        if state::set_turn_progress(store, turn_id, attempt_id, Some(tool_name))
                            .is_err()
                        {
                            cancel_stream.store(true, Ordering::SeqCst);
                            return;
                        }
                        on_update(DiscussionUpdate {
                            vault_changed: false,
                        });
                    }
                    CliStreamEvent::TextDelta(delta) => {
                        if state::append_turn_text(store, turn_id, attempt_id, delta).is_err() {
                            cancel_stream.store(true, Ordering::SeqCst);
                            return;
                        }
                        on_update(DiscussionUpdate {
                            vault_changed: false,
                        });
                    }
                },
            )
            .await
            .map_err(AgentFailure::from)?;

            let mut guard = shared_state.lock().unwrap_or_else(|e| e.into_inner());
            let evidence = std::mem::take(&mut guard.0);
            let payload = std::mem::take(&mut guard.1);
            (payload, evidence)
        }
    };

    let total_prescan_candidates = prescan.bloated_pages.len()
        + prescan.stale_tentative_pages.len()
        + prescan.candidate_duplicate_pairs.len()
        + prescan.broken_source_pages.len()
        + usize::from(prescan.pending_raw_count > 0);
    if payload.findings.len() >= MAX_LINT_FINDINGS
        && total_prescan_candidates > MAX_LINT_FINDINGS
        && !payload.has_more
    {
        payload.has_more = true;
        let _ = state::save_turn_lint_payload(store, turn_id, attempt_id, &payload);
    }

    let _ = store.state_db().set_last_lint_at(now_ms());
    let current = state::turn_execution(store, turn_id).map_err(AgentFailure::from)?;
    let citations = extract_used_citations(&current.text, &final_evidence);
    state::bind_message_citations(store, turn_id, attempt_id, &citations)
        .map_err(AgentFailure::from)?;
    state::finish_turn(store, turn_id, attempt_id).map_err(AgentFailure::from)?;
    on_update(DiscussionUpdate {
        vault_changed: false,
    });

    Ok(LintRunOutcome {
        prescan,
        findings: payload.public_findings(),
        has_more: payload.has_more,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_lint_tool(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    name: &str,
    arguments: &Value,
    defs: &[crate::model::ToolDefinition],
    evidence: &mut protocol::TurnEvidenceTracker,
    payload: &mut LintTurnPayload,
) -> Value {
    let value = match name {
        "wiki_read_index" => serde_json::from_value::<tools::WikiReadIndexArgs>(arguments.clone())
            .map_err(|_| {
                protocol::diagnose_tool_arguments(defs, name, arguments)
                    .unwrap_or_else(|| "Invalid wiki_read_index arguments".into())
            })
            .and_then(|a| tools::exec_wiki_read_index(store, &a))
            .unwrap_or_else(|e| json!({"error": e})),

        "wiki_read_pages" => serde_json::from_value::<tools::WikiReadPagesArgs>(arguments.clone())
            .map_err(|_| {
                protocol::diagnose_tool_arguments(defs, name, arguments)
                    .unwrap_or_else(|| "Invalid wiki_read_pages arguments".into())
            })
            .and_then(|a| {
                tools::exec_wiki_read_pages(store, &a.rel_paths, a.start_char, a.max_total_chars, 5)
            })
            .unwrap_or_else(|e| json!({"error": e})),

        "wiki_search" => serde_json::from_value::<tools::WikiSearchArgs>(arguments.clone())
            .map_err(|_| {
                protocol::diagnose_tool_arguments(defs, name, arguments)
                    .unwrap_or_else(|| "Invalid wiki_search arguments".into())
            })
            .and_then(|a| tools::exec_wiki_search(store, &a))
            .unwrap_or_else(|e| json!({"error": e})),

        "raw_read" => serde_json::from_value::<tools::RawReadArgs>(arguments.clone())
            .map_err(|_| {
                protocol::diagnose_tool_arguments(defs, name, arguments)
                    .unwrap_or_else(|| "Invalid raw_read arguments".into())
            })
            .and_then(|a| tools::exec_raw_read(store, &a))
            .unwrap_or_else(|e| json!({"error": e})),

        "lint_propose_finding" => {
            let res = handle_lint_propose_finding(store, arguments, defs, evidence, payload);
            let _ = state::save_turn_lint_payload(store, turn_id, attempt_id, payload);
            res
        }
        other => json!({
            "accepted": false,
            "error": protocol::diagnose_tool_arguments(defs, other, arguments)
                .unwrap_or_else(|| format!("Unknown tool '{other}'"))
        }),
    };
    evidence.record_value(&value);
    value
}

fn handle_lint_propose_finding(
    store: &VaultStore,
    arguments: &Value,
    defs: &[crate::model::ToolDefinition],
    evidence: &protocol::TurnEvidenceTracker,
    payload: &mut LintTurnPayload,
) -> Value {
    if payload.findings.len() >= MAX_LINT_FINDINGS {
        payload.has_more = true;
        return json!({
            "accepted": false,
            "limit_reached": true,
            "message": "Maximum 5 findings reached for this lint batch. Summarize findings cleanly and let the user run another batch later."
        });
    }
    let args = match serde_json::from_value::<tools::LintProposeFindingArgs>(arguments.clone()) {
        Ok(a) => a,
        Err(_) => {
            return json!({
                "accepted": false,
                "error": protocol::diagnose_tool_arguments(defs, "lint_propose_finding", arguments)
                    .unwrap_or_else(|| "Invalid lint_propose_finding arguments".into())
            });
        }
    };
    let Some(kind) = LintFindingKind::parse(&args.kind) else {
        return json!({"accepted": false, "error": "Invalid finding kind"});
    };
    let Some(severity) = LintSeverity::parse(&args.severity) else {
        return json!({"accepted": false, "error": "Invalid finding severity"});
    };
    let Some(resolution_mode) = LintResolutionMode::parse(&args.resolution_mode) else {
        return json!({"accepted": false, "error": "Invalid resolution_mode"});
    };
    if args.title.trim().is_empty() || args.explanation.trim().is_empty() {
        return json!({"accepted": false, "error": "title and explanation must not be empty"});
    }

    // Mandatory raw_read verification before proposing automated resolution for a contradiction.
    if kind == LintFindingKind::Contradiction
        && resolution_mode == LintResolutionMode::ProposedOps
        && (args.evidence_raw_paths.is_empty()
            || !args
                .evidence_raw_paths
                .iter()
                .all(|rp| evidence.raw_was_read(rp)))
    {
        return json!({
            "accepted": false,
            "error": "Before proposing ops to resolve a contradiction, call raw_read on the underlying raw originals and list their paths in evidence_raw_paths (or use resolution_mode='ask_user' with ops=[])."
        });
    }

    let (staged_ops, preview_changes, affected_paths, destructive) = match resolution_mode {
        LintResolutionMode::AskUser => {
            if !args.ops.is_empty() {
                return json!({
                    "accepted": false,
                    "error": "resolution_mode='ask_user' must pass ops=[]"
                });
            }
            (Vec::new(), Vec::new(), Vec::new(), false)
        }
        LintResolutionMode::ProposedOps => {
            let policy = tools::TranslationPolicy {
                evidence,
                max_ops: 3,
                restrict_existing_collections: false,
                enforce_anti_shrinkage: false,
                allow_merge: true,
                add_sources: &[],
            };
            let ops = match tools::translate_flat_write_ops(store, &args.ops, &policy) {
                Ok(ops) => ops,
                Err(err) => return json!({"accepted": false, "error": err}),
            };
            let preview = match tools::simulate_preview_changes(store, &ops) {
                Ok(p) => p,
                Err(err) => return json!({"accepted": false, "error": err}),
            };
            let destructive = ops
                .iter()
                .any(|o| matches!(o, WikiMutationOp::MergeArchive { .. }));
            let mut affected = Vec::new();
            for ch in &preview {
                if !affected.contains(&ch.rel_path) {
                    affected.push(ch.rel_path.clone());
                }
            }
            (ops, preview, affected, destructive)
        }
    };

    let evidence_raw_ids: Vec<String> = args
        .evidence_raw_paths
        .iter()
        .filter_map(|p| {
            super::resolve_raw_ref(store, p)
                .ok()
                .map(|r| r.record_key.id)
                .or_else(|| {
                    p.rsplit('/')
                        .next()
                        .and_then(|n| n.strip_suffix(".md"))
                        .map(str::to_owned)
                })
        })
        .collect();

    let finding_id = format!("lint_{}", Uuid::new_v4().simple());
    let finding = LintFinding {
        id: finding_id.clone(),
        kind,
        severity,
        title: args.title.chars().take(120).collect(),
        explanation: args.explanation.chars().take(1000).collect(),
        affected_paths,
        evidence_raw_ids,
        resolution_mode,
        destructive,
        preview_changes,
        status: LintFindingStatus::Pending,
    };
    payload.findings.push(StoredLintFinding {
        finding,
        staged_ops,
        staged_at_ms: now_ms(),
    });

    json!({
        "accepted": true,
        "finding_id": finding_id,
        "count": payload.findings.len(),
        "remaining_slots": MAX_LINT_FINDINGS.saturating_sub(payload.findings.len())
    })
}

/// Phase 3: Atomically apply user-selected Lint findings after re-verifying every target
/// `expected_sha256`, active draft, and iCloud dataless state. All-or-nothing.
pub fn apply_lint_findings(
    store: &VaultStore,
    conversation_id: &str,
    turn_id: &str,
    finding_ids: &[String],
    request_id: &str,
) -> crate::vault::Result<LintApplyResult> {
    if finding_ids.is_empty() || request_id.trim().is_empty() {
        return Err(VaultError::Invalid);
    }
    // Idempotent replay when the same `request_id` was already committed for this lint turn.
    if let Some((existing, _)) = store.state_db().read_op_by_request_id(request_id)? {
        if existing.turn_id.as_deref() == Some(turn_id) && existing.action == OpAction::Lint {
            if let Some((stored_conv, payload)) = state::load_turn_lint_payload(store, turn_id)?
                && stored_conv == conversation_id
            {
                let touched: HashSet<&str> =
                    existing.touched_paths.iter().map(String::as_str).collect();
                let to_heal: Vec<String> = payload
                    .findings
                    .iter()
                    .filter(|s| {
                        finding_ids.iter().any(|id| id == &s.finding.id)
                            && s.finding.status == LintFindingStatus::Pending
                            && !s.finding.affected_paths.is_empty()
                            && s.finding
                                .affected_paths
                                .iter()
                                .all(|p| touched.contains(p.as_str()))
                    })
                    .map(|s| s.finding.id.clone())
                    .collect();
                if !to_heal.is_empty() {
                    let _ = state::mark_lint_findings_applied(store, turn_id, &to_heal);
                }
            }
            return Ok(LintApplyResult {
                receipt: Some(existing),
                conflicts: Vec::new(),
            });
        }
        return Err(VaultError::RequestConflict);
    }
    let Some((stored_conv, payload)) = state::load_turn_lint_payload(store, turn_id)? else {
        return Err(VaultError::Unavailable);
    };
    if stored_conv != conversation_id {
        return Err(VaultError::Unavailable);
    }

    let wanted: HashSet<&str> = finding_ids.iter().map(String::as_str).collect();
    let mut selected_finding_ids: Vec<String> = Vec::new();
    let mut selected_titles: Vec<String> = Vec::new();
    let mut combined_ops: Vec<WikiMutationOp> = Vec::new();
    let mut target_checks: Vec<(String, String, i64)> = Vec::new();
    let mut seen_targets: HashSet<String> = HashSet::new();

    for stored in &payload.findings {
        if !wanted.contains(stored.finding.id.as_str()) {
            continue;
        }
        if stored.finding.status != LintFindingStatus::Pending
            || stored.finding.resolution_mode != LintResolutionMode::ProposedOps
            || stored.staged_ops.is_empty()
        {
            return Err(VaultError::Invalid);
        }
        for op in &stored.staged_ops {
            for (path, expected_sha) in op_targets(op) {
                let norm = normalize_rel_path(&path).map_err(|_| VaultError::Invalid)?;
                if !seen_targets.insert(norm.clone()) {
                    // Two selected findings modify the same page; apply one at a time.
                    return Err(VaultError::Conflict);
                }
                target_checks.push((norm, expected_sha, stored.staged_at_ms));
            }
            combined_ops.push(op.clone());
        }
        selected_finding_ids.push(stored.finding.id.clone());
        selected_titles.push(stored.finding.title.clone());
    }
    if selected_finding_ids.is_empty() {
        return Err(VaultError::Unavailable);
    }

    // Pre-flight structured conflict check before calling `apply_staged_ops`.
    let conflicts = check_staged_conflicts(store, &target_checks)?;
    if !conflicts.is_empty() {
        return Ok(LintApplyResult {
            receipt: None,
            conflicts,
        });
    }

    let summary = if selected_titles.len() == 1 {
        selected_titles[0].clone()
    } else {
        format!("Applied {} lint findings", selected_titles.len())
    };
    let req = CommitOpsRequest {
        request_id: request_id.to_owned(),
        batch_id: None,
        turn_id: Some(turn_id.to_owned()),
        actor: OpActor::Ai,
        action: OpAction::Lint,
        summary,
        raw_ids: Vec::new(),
        consume_draft_key: None,
        ops: combined_ops,
    };

    match store.apply_staged_ops(&req) {
        Ok(receipt) => {
            // Re-read & update `lint_findings_json` inside a `BEGIN IMMEDIATE` transaction
            // so concurrent updates to other findings on the same turn are never clobbered.
            state::mark_lint_findings_applied(store, turn_id, &selected_finding_ids)?;
            let _ = store
                .cache_db()
                .emit_ui_change("discussion", conversation_id, false);
            Ok(LintApplyResult {
                receipt: Some(receipt),
                conflicts: Vec::new(),
            })
        }
        Err(VaultError::Conflict) => {
            let post_conflicts = check_staged_conflicts(store, &target_checks)?;
            if !post_conflicts.is_empty() {
                Ok(LintApplyResult {
                    receipt: None,
                    conflicts: post_conflicts,
                })
            } else {
                Err(VaultError::Conflict)
            }
        }
        Err(e) => Err(e),
    }
}

fn op_targets(op: &WikiMutationOp) -> Vec<(String, String)> {
    match op {
        WikiMutationOp::Create { .. } => Vec::new(),
        WikiMutationOp::Append {
            rel_path,
            expected_sha256,
            ..
        }
        | WikiMutationOp::Update {
            rel_path,
            expected_sha256,
            ..
        }
        | WikiMutationOp::UpdateMeta {
            rel_path,
            expected_sha256,
            ..
        } => vec![(rel_path.clone(), expected_sha256.clone())],
        WikiMutationOp::MergeArchive {
            source_rel_path,
            source_expected_sha256,
            target_rel_path,
            target_expected_sha256,
            ..
        } => vec![
            (source_rel_path.clone(), source_expected_sha256.clone()),
            (target_rel_path.clone(), target_expected_sha256.clone()),
        ],
    }
}

fn check_staged_conflicts(
    store: &VaultStore,
    targets: &[(String, String, i64)],
) -> crate::vault::Result<Vec<UndoConflict>> {
    let mut conflicts = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    for (rel_path, expected_sha, staged_at_ms) in targets {
        if seen.insert(rel_path.clone(), ()).is_some() {
            continue;
        }
        let abs = layout::safe_vault_join(store.vault_root(), rel_path)?;
        let cached = store.cache_db().read_wiki_detail(rel_path).ok().flatten();
        let title = cached
            .as_ref()
            .map(|c| c.title.clone())
            .unwrap_or_else(|| rel_path.clone());
        let record_key = cached.as_ref().map(|c| c.record_key.clone());

        if is_path_evicted_in_icloud(&abs) {
            conflicts.push(UndoConflict {
                rel_path: rel_path.clone(),
                record_key,
                title,
                reason: UndoConflictReason::IcloudDataless,
            });
            continue;
        }
        let meta = match fs::symlink_metadata(&abs) {
            Ok(m) if m.is_file() && !m.file_type().is_symlink() => m,
            _ => {
                conflicts.push(UndoConflict {
                    rel_path: rel_path.clone(),
                    record_key,
                    title,
                    reason: UndoConflictReason::Deleted,
                });
                continue;
            }
        };
        if is_dataless(&meta) {
            conflicts.push(UndoConflict {
                rel_path: rel_path.clone(),
                record_key,
                title,
                reason: UndoConflictReason::IcloudDataless,
            });
            continue;
        }
        let page_id = record_key.as_ref().map(|k| k.id.as_str());
        if store
            .state_db()
            .has_conflicting_draft(rel_path, page_id, None)?
        {
            conflicts.push(UndoConflict {
                rel_path: rel_path.clone(),
                record_key,
                title,
                reason: UndoConflictReason::DraftActive,
            });
            continue;
        }
        let bytes = fs::read(&abs)?;
        let disk_sha = sha256_hex(&bytes);
        if disk_sha != *expected_sha {
            let reason = if store.state_db().is_known_internal_after_hash(
                rel_path,
                &disk_sha,
                *staged_at_ms,
            )? {
                UndoConflictReason::NewerEdit
            } else {
                UndoConflictReason::ExternalEdit
            };
            conflicts.push(UndoConflict {
                rel_path: rel_path.clone(),
                record_key,
                title,
                reason,
            });
        }
    }
    Ok(conflicts)
}

fn contains_tentative_marker(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    const MARKERS: [&str; 9] = [
        "待定",
        "考虑",
        "未决定",
        "暂定",
        "todo",
        "tbd",
        "tentative",
        "considering",
        "maybe",
    ];
    MARKERS
        .iter()
        .any(|m| lower.contains(m) || body.contains(m))
}

fn lexical_tokens(text: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    for part in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let chars: Vec<char> = part.chars().collect();
        if chars.iter().all(|c| c.is_ascii()) {
            if chars.len() >= 2 {
                set.insert(part.to_ascii_lowercase());
            }
        } else if chars.len() <= 2 {
            set.insert(part.to_owned());
        } else {
            for win in chars.windows(2) {
                set.insert(win.iter().collect());
            }
        }
    }
    set
}

fn jaccard(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    inter / union
}

fn lint_instruction(language: &str) -> String {
    format!(
        r#"You are Memivy's Wiki Health Auditor (Lint). Inspect the vault catalog and `deterministic_prescan` hints to identify up to 5 high-value, concrete health findings (duplicate pages, cross-page contradictions, bloated pages >6000 chars, stale tentative items, or uncompiled raw backlog). Reply concisely in the user's language (fallback UI language: {language}).

Rules:
- NEVER invent issues; if the vault is healthy, report that cleanly with 0 findings.
- Use `wiki_read_pages` to read EVERY target page in full before proposing any `ops`.
- For ANY contradiction (`kind: "contradiction"`): you MUST call `raw_read` on the underlying `raw/` originals to compare exact wording and timestamps. If temporal precedence or user intent is genuinely ambiguous, emit `resolution_mode: "ask_user"` with `ops: []` and ask the user to decide in chat.
- Record each verified finding via `lint_propose_finding` (max 5 calls). For duplicate merges, include BOTH an `update` op for the target page and a `merge_archive` op pointing to `merge_into_rel_path`.
- After proposing findings, write a brief Markdown summary citing `memivy://wiki/<page_id>` / `memivy://raw/<raw_id>` links so the user can review and click Apply."#
    )
}
