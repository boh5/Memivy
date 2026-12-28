//! Durable conversation, turn, checkpoint, citation, and Lint proposal state on `StateDb`.
use super::lint::{LintFinding, LintTurnPayload};
use crate::{
    fs_util::sha256_bytes,
    vault::{
        OpReceipt, RecordKind, Result, VaultConversation, VaultError, VaultMessageCitation,
        VaultStore, state_db::now_ms,
    },
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const TURN_CHECKPOINT_MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_ASSISTANT_TEXT_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnOperation {
    pub operation_id: String,
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub result: Option<Value>,
    pub op_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnExecution {
    pub turn_id: String,
    pub attempt_id: String,
    pub conversation_id: String,
    pub user_message_id: String,
    pub assistant_message_id: String,
    pub input_text: String,
    pub text: String,
    pub state: String,
    pub progress: Option<String>,
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_origin: Option<String>,
    pub protocol: Vec<Value>,
    pub focused_paths: Vec<String>,
    pub follow_ups: Vec<String>,
    pub operations: Vec<TurnOperation>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedMessageCitation {
    pub kind: RecordKind,
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    pub available: bool,
    pub edited_since_cited: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RichVaultMessage {
    pub seq: i64,
    pub id: String,
    pub turn_id: String,
    pub conversation_id: String,
    pub role: String,
    pub text: String,
    pub status: String,
    pub error_code: Option<String>,
    pub created_at: i64,
    pub progress: Option<String>,
    pub followups: Vec<String>,
    pub receipts: Vec<OpReceipt>,
    pub citations: Vec<ResolvedMessageCitation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lint_findings: Vec<LintFinding>,
    #[serde(default)]
    pub lint_has_more: bool,
}

#[derive(Clone, Debug)]
pub struct HistorySnapshot {
    pub summary: String,
    pub summary_through_seq: i64,
    pub messages: Vec<Value>,
}

/// Fence check: only the active attempt on a `processing` turn may persist deltas or commits.
pub(crate) fn turn_fence(db: &Connection, turn_id: &str, attempt_id: &str) -> Result<()> {
    let valid: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM turns t
            JOIN messages m ON m.turn_id = t.id AND m.role = 'assistant'
            WHERE t.id = ?1 AND t.active_attempt = ?2 AND m.status = 'processing'
        )",
        params![turn_id, attempt_id],
        |r| r.get(0),
    )?;
    if valid {
        Ok(())
    } else {
        Err(VaultError::Conflict)
    }
}

/// Start (or idempotently resume) a durable discussion or lint turn inside `state.db`.
pub fn begin_turn(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    conversation_id: &str,
    input_text: &str,
    focused_paths: &[String],
    input_origin_json: Option<&str>,
) -> Result<TurnExecution> {
    if turn_id.trim().is_empty()
        || attempt_id.trim().is_empty()
        || conversation_id.trim().is_empty()
        || input_text.trim().is_empty()
        || input_text.len() > 128 * 1024
        || focused_paths.len() > 32
    {
        return Err(VaultError::Invalid);
    }
    let fp = sha256_bytes(
        serde_json::to_vec(&(conversation_id, input_text, focused_paths))
            .map_err(|_| VaultError::Invalid)?
            .as_slice(),
    )
    .to_vec();

    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(existing_fp) = tx
        .query_row(
            "SELECT fingerprint FROM turns WHERE id=?1",
            [turn_id],
            |r| r.get::<_, Vec<u8>>(0),
        )
        .optional()?
    {
        if existing_fp != fp {
            return Err(VaultError::RequestConflict);
        }
        tx.commit()?;
        return turn_execution(store, turn_id);
    }

    let conv_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE id=?1)",
        [conversation_id],
        |r| r.get(0),
    )?;
    if !conv_exists {
        return Err(VaultError::Unavailable);
    }

    let ts = now_ms();
    let user_msg_id = Uuid::new_v4().to_string();
    let assistant_msg_id = Uuid::new_v4().to_string();
    let focused_json = serde_json::to_string(focused_paths).map_err(|_| VaultError::Invalid)?;

    tx.execute(
        "INSERT INTO turns(id, conversation_id, fingerprint, active_attempt, protocol_messages, focused_paths, input_origin, follow_ups, progress, lint_findings_json, created_at)
         VALUES(?1, ?2, ?3, ?4, '[]', ?5, ?6, '[]', NULL, NULL, ?7)",
        params![
            turn_id,
            conversation_id,
            fp,
            attempt_id,
            focused_json,
            input_origin_json,
            ts
        ],
    )?;
    tx.execute(
        "INSERT INTO messages(id, turn_id, conversation_id, role, text, status, error_code, created_at)
         VALUES(?1, ?2, ?3, 'user', ?4, 'complete', NULL, ?5)",
        params![user_msg_id, turn_id, conversation_id, input_text, ts],
    )?;
    tx.execute(
        "INSERT INTO messages(id, turn_id, conversation_id, role, text, status, error_code, created_at)
         VALUES(?1, ?2, ?3, 'assistant', '', 'processing', NULL, ?4)",
        params![assistant_msg_id, turn_id, conversation_id, ts],
    )?;
    tx.execute(
        "UPDATE conversations SET updated_at=?2 WHERE id=?1",
        params![conversation_id, ts],
    )?;
    tx.commit()?;
    let _ = store
        .cache_db()
        .emit_ui_change("discussion", conversation_id, false);
    turn_execution(store, turn_id)
}

/// Re-arm a failed, cancelled, or interrupted turn for retry under a new `attempt_id`.
pub fn retry_turn(
    store: &VaultStore,
    turn_id: &str,
    new_attempt_id: &str,
) -> Result<TurnExecution> {
    if turn_id.trim().is_empty() || new_attempt_id.trim().is_empty() {
        return Err(VaultError::Invalid);
    }
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (conv_id, status, error_code, protocol_json): (String, String, Option<String>, String) = tx
        .query_row(
            "SELECT m.conversation_id, m.status, m.error_code, t.protocol_messages
             FROM messages m JOIN turns t ON t.id = m.turn_id
             WHERE m.turn_id=?1 AND m.role='assistant'",
            [turn_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .ok_or(VaultError::Unavailable)?;
    if matches!(status.as_str(), "complete" | "processing")
        || error_code.as_deref() == Some("changes_undone")
    {
        return Err(VaultError::Conflict);
    }
    let has_undone_ops: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM ops WHERE turn_id=?1 AND status='undone')",
        [turn_id],
        |r| r.get(0),
    )?;
    if has_undone_ops {
        return Err(VaultError::Conflict);
    }
    // Reconstruct durable checkpointed assistant text so partial uncheckpointed stream chunks
    // from a failed attempt are never duplicated on retry.
    let checkpointed_text = reconstruct_checkpointed_assistant_text(&protocol_json);
    tx.execute(
        "UPDATE turns SET active_attempt=?2, progress=NULL WHERE id=?1",
        params![turn_id, new_attempt_id],
    )?;
    tx.execute(
        "UPDATE messages SET text=?2, status='processing', error_code=NULL WHERE turn_id=?1 AND role='assistant'",
        params![turn_id, checkpointed_text],
    )?;
    tx.execute(
        "UPDATE conversations SET updated_at=?2 WHERE id=?1",
        params![conv_id, now_ms()],
    )?;
    tx.commit()?;
    let _ = store
        .cache_db()
        .emit_ui_change("discussion", &conv_id, false);
    turn_execution(store, turn_id)
}

fn reconstruct_checkpointed_assistant_text(protocol_json: &str) -> String {
    let Ok(values) = serde_json::from_str::<Vec<Value>>(protocol_json) else {
        return String::new();
    };
    let Ok(checkpoints) = super::protocol::decode_checkpoints(&values) else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for cp in checkpoints {
        if let crate::model::Message::Assistant { content, .. } = cp.message {
            let text: String = content
                .into_iter()
                .filter_map(|part| match part {
                    crate::model::AssistantContent::Text(t) if !t.text.is_empty() => Some(t.text),
                    _ => None,
                })
                .collect();
            if !text.is_empty() {
                parts.push(text);
            }
        }
    }
    parts.join("\n\n")
}

/// Cancel an in-flight turn cleanly so late provider chunks or tool commits are fenced off.
pub fn cancel_turn(store: &VaultStore, turn_id: &str) -> Result<()> {
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let conv_id: Option<String> = tx
        .query_row(
            "SELECT conversation_id FROM turns WHERE id=?1",
            [turn_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(conv_id) = conv_id else {
        return Err(VaultError::Unavailable);
    };
    tx.execute(
        "UPDATE turns SET active_attempt=NULL, progress=NULL WHERE id=?1",
        [turn_id],
    )?;
    tx.execute(
        "UPDATE messages SET status='cancelled', error_code=NULL WHERE turn_id=?1 AND role='assistant' AND status='processing'",
        [turn_id],
    )?;
    tx.commit()?;
    let _ = store
        .cache_db()
        .emit_ui_change("discussion", &conv_id, false);
    Ok(())
}

/// Fenced terminal stop (`failed`, `cancelled`, or `interrupted`).
pub fn stop_turn(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    status: &str,
    error_code: Option<&str>,
) -> Result<()> {
    if !matches!(status, "failed" | "cancelled" | "interrupted") {
        return Err(VaultError::Invalid);
    }
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if turn_fence(&tx, turn_id, attempt_id).is_err() {
        return Ok(());
    }
    let conv_id: String = tx.query_row(
        "SELECT conversation_id FROM turns WHERE id=?1",
        [turn_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE turns SET active_attempt=NULL, progress=NULL WHERE id=?1",
        [turn_id],
    )?;
    tx.execute(
        "UPDATE messages SET status=?2, error_code=?3 WHERE turn_id=?1 AND role='assistant'",
        params![turn_id, status, error_code],
    )?;
    tx.commit()?;
    let _ = store
        .cache_db()
        .emit_ui_change("discussion", &conv_id, false);
    Ok(())
}

/// Mark any orphaned `processing` turns as `interrupted` on app startup.
pub fn interrupt_stale_turns(store: &VaultStore) -> Result<usize> {
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let updated = tx.execute(
        "UPDATE messages SET status='interrupted', error_code=NULL WHERE role='assistant' AND status='processing'",
        [],
    )?;
    tx.execute(
        "UPDATE turns SET active_attempt=NULL, progress=NULL WHERE active_attempt IS NOT NULL",
        [],
    )?;
    tx.commit()?;
    Ok(updated)
}

pub fn turn_execution(store: &VaultStore, turn_id: &str) -> Result<TurnExecution> {
    let db = store.state_db().connect()?;
    let (
        conversation_id,
        active_attempt,
        protocol_json,
        focused_json,
        input_origin,
        follow_ups_json,
        progress,
    ): (
        String,
        Option<String>,
        String,
        String,
        Option<String>,
        String,
        Option<String>,
    ) = db
        .query_row(
            "SELECT conversation_id, active_attempt, protocol_messages, focused_paths, input_origin, follow_ups, progress
             FROM turns WHERE id=?1",
            [turn_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?
        .ok_or(VaultError::Unavailable)?;

    let (user_message_id, input_text): (String, String) = db.query_row(
        "SELECT id, text FROM messages WHERE turn_id=?1 AND role='user'",
        [turn_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (assistant_message_id, text, state, error_code): (String, String, String, Option<String>) =
        db.query_row(
            "SELECT id, text, status, error_code FROM messages WHERE turn_id=?1 AND role='assistant'",
            [turn_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;

    let mut stmt = db.prepare(
        "SELECT operation_id, call_id, name, arguments, result, op_id
         FROM agent_operations WHERE turn_id=?1 ORDER BY created_at ASC, operation_id ASC",
    )?;
    let operations = stmt
        .query_map([turn_id], |r| {
            let args_s: String = r.get(3)?;
            let res_s: Option<String> = r.get(4)?;
            Ok(TurnOperation {
                operation_id: r.get(0)?,
                call_id: r.get(1)?,
                name: r.get(2)?,
                arguments: serde_json::from_str(&args_s).unwrap_or(Value::Null),
                result: res_s.and_then(|s| serde_json::from_str(&s).ok()),
                op_id: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok(TurnExecution {
        turn_id: turn_id.to_owned(),
        attempt_id: active_attempt.unwrap_or_default(),
        conversation_id,
        user_message_id,
        assistant_message_id,
        input_text,
        text,
        state,
        progress,
        error_code,
        input_origin,
        protocol: serde_json::from_str(&protocol_json).map_err(|_| VaultError::Integrity)?,
        focused_paths: serde_json::from_str(&focused_json).map_err(|_| VaultError::Integrity)?,
        follow_ups: serde_json::from_str(&follow_ups_json).map_err(|_| VaultError::Integrity)?,
        operations,
    })
}

pub(crate) fn set_turn_progress(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    progress: Option<&str>,
) -> Result<()> {
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    turn_fence(&tx, turn_id, attempt_id)?;
    tx.execute(
        "UPDATE turns SET progress=?2 WHERE id=?1",
        params![turn_id, progress],
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn append_turn_text(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    delta: &str,
) -> Result<()> {
    if delta.is_empty() {
        return Ok(());
    }
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    turn_fence(&tx, turn_id, attempt_id)?;
    let existing: String = tx.query_row(
        "SELECT text FROM messages WHERE turn_id=?1 AND role='assistant'",
        [turn_id],
        |r| r.get(0),
    )?;
    if existing.len() + delta.len() > MAX_ASSISTANT_TEXT_BYTES {
        return Err(VaultError::Invalid);
    }
    tx.execute(
        "UPDATE messages SET text = text || ?2 WHERE turn_id=?1 AND role='assistant'",
        params![turn_id, delta],
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn checkpoint_turn_protocol(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    protocol: &[Value],
) -> Result<()> {
    let encoded = serde_json::to_string(protocol).map_err(|_| VaultError::Invalid)?;
    if encoded.len() > TURN_CHECKPOINT_MAX_BYTES {
        return Err(VaultError::Invalid);
    }
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    turn_fence(&tx, turn_id, attempt_id)?;
    tx.execute(
        "UPDATE turns SET protocol_messages=?2 WHERE id=?1",
        params![turn_id, encoded],
    )?;
    tx.commit()?;
    Ok(())
}

/// Clear incompatible API checkpoints and partial text before a fresh CLI retry attempt.
/// Existing committed `ops` / receipts remain intact and are summarized into the prompt.
pub(crate) fn reset_turn_for_cli_retry(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    clear_lint_findings: bool,
) -> Result<()> {
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    turn_fence(&tx, turn_id, attempt_id)?;
    if clear_lint_findings {
        tx.execute(
            "UPDATE turns SET protocol_messages='[]', lint_findings_json=NULL WHERE id=?1",
            [turn_id],
        )?;
    } else {
        tx.execute(
            "UPDATE turns SET protocol_messages='[]' WHERE id=?1",
            [turn_id],
        )?;
    }
    tx.execute(
        "UPDATE messages SET text='' WHERE turn_id=?1 AND role='assistant'",
        [turn_id],
    )?;
    tx.commit()?;
    Ok(())
}

/// Summarize already-committed receipts for `turn_id` so a CLI retry never double-writes.
pub(crate) fn turn_committed_receipts_summary(store: &VaultStore, turn_id: &str) -> Vec<Value> {
    let Ok(ops) = store.state_db().ops_for_turn(turn_id) else {
        return Vec::new();
    };
    ops.into_iter()
        .filter(|op| op.status == crate::vault::OpStatus::Applied)
        .map(|op| {
            serde_json::json!({
                "op_id": op.op_id,
                "action": op.action,
                "summary": op.summary,
                "touched_paths": op.touched_paths,
            })
        })
        .collect()
}

pub(crate) fn stage_turn_operation(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    call_id: &str,
    name: &str,
    arguments: &Value,
) -> Result<TurnOperation> {
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    turn_fence(&tx, turn_id, attempt_id)?;
    if let Some(existing) = tx
        .query_row(
            "SELECT operation_id, call_id, name, arguments, result, op_id
             FROM agent_operations WHERE turn_id=?1 AND call_id=?2",
            params![turn_id, call_id],
            |r| {
                let args_s: String = r.get(3)?;
                let res_s: Option<String> = r.get(4)?;
                Ok(TurnOperation {
                    operation_id: r.get(0)?,
                    call_id: r.get(1)?,
                    name: r.get(2)?,
                    arguments: serde_json::from_str(&args_s).unwrap_or(Value::Null),
                    result: res_s.and_then(|s| serde_json::from_str(&s).ok()),
                    op_id: r.get(5)?,
                })
            },
        )
        .optional()?
    {
        tx.commit()?;
        return Ok(existing);
    }
    let op_uuid = Uuid::new_v4().to_string();
    let args_json = serde_json::to_string(arguments).map_err(|_| VaultError::Invalid)?;
    tx.execute(
        "INSERT INTO agent_operations(operation_id, turn_id, call_id, name, arguments, result, op_id, created_at)
         VALUES(?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6)",
        params![op_uuid, turn_id, call_id, name, args_json, now_ms()],
    )?;
    tx.commit()?;
    Ok(TurnOperation {
        operation_id: op_uuid,
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.clone(),
        result: None,
        op_id: None,
    })
}

pub(crate) fn complete_turn_operation(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    operation_id: &str,
    result: &Value,
    op_id: Option<&str>,
) -> Result<()> {
    let res_json = serde_json::to_string(result).map_err(|_| VaultError::Invalid)?;
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    turn_fence(&tx, turn_id, attempt_id)?;
    tx.execute(
        "UPDATE agent_operations SET result=?3, op_id=COALESCE(?4, op_id) WHERE turn_id=?1 AND operation_id=?2",
        params![turn_id, operation_id, res_json, op_id],
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn finish_turn(store: &VaultStore, turn_id: &str, attempt_id: &str) -> Result<()> {
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    turn_fence(&tx, turn_id, attempt_id)?;
    let conv_id: String = tx.query_row(
        "SELECT conversation_id FROM turns WHERE id=?1",
        [turn_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE turns SET active_attempt=NULL, progress=NULL WHERE id=?1",
        [turn_id],
    )?;
    tx.execute(
        "UPDATE messages SET status='complete', error_code=NULL WHERE turn_id=?1 AND role='assistant'",
        [turn_id],
    )?;
    tx.execute(
        "UPDATE conversations SET updated_at=?2 WHERE id=?1",
        params![conv_id, now_ms()],
    )?;
    tx.commit()?;
    let _ = store
        .cache_db()
        .emit_ui_change("discussion", &conv_id, false);
    Ok(())
}

pub(crate) fn save_turn_followups(
    store: &VaultStore,
    turn_id: &str,
    followups: &[String],
) -> Result<()> {
    let encoded = serde_json::to_string(followups).map_err(|_| VaultError::Invalid)?;
    let db = store.state_db().connect()?;
    db.execute(
        "UPDATE turns SET follow_ups=?2 WHERE id=?1",
        params![turn_id, encoded],
    )?;
    Ok(())
}

pub(crate) fn save_turn_lint_payload(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    payload: &LintTurnPayload,
) -> Result<()> {
    let encoded = serde_json::to_string(payload).map_err(|_| VaultError::Invalid)?;
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    turn_fence(&tx, turn_id, attempt_id)?;
    tx.execute(
        "UPDATE turns SET lint_findings_json=?2 WHERE id=?1",
        params![turn_id, encoded],
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn load_turn_lint_payload(
    store: &VaultStore,
    turn_id: &str,
) -> Result<Option<(String, LintTurnPayload)>> {
    let db = store.state_db().connect()?;
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT conversation_id, lint_findings_json FROM turns WHERE id=?1",
            [turn_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((conv_id, json_opt)) = row else {
        return Err(VaultError::Unavailable);
    };
    let Some(json_str) = json_opt else {
        return Ok(None);
    };
    let payload: LintTurnPayload =
        serde_json::from_str(&json_str).map_err(|_| VaultError::Integrity)?;
    Ok(Some((conv_id, payload)))
}

/// Atomically mark applied Lint finding IDs inside a `BEGIN IMMEDIATE` transaction
/// re-reading the latest `turns.lint_findings_json` to prevent RMW races.
pub(crate) fn mark_lint_findings_applied(
    store: &VaultStore,
    turn_id: &str,
    applied_ids: &[String],
) -> Result<()> {
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT lint_findings_json FROM turns WHERE id=?1",
            [turn_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(json_str) = existing else {
        return Err(VaultError::Unavailable);
    };
    let mut payload: LintTurnPayload =
        serde_json::from_str(&json_str).map_err(|_| VaultError::Integrity)?;
    for stored in &mut payload.findings {
        if applied_ids.iter().any(|id| id == &stored.finding.id) {
            stored.finding.status = super::lint::LintFindingStatus::Applied;
        }
    }
    let encoded = serde_json::to_string(&payload).map_err(|_| VaultError::Invalid)?;
    tx.execute(
        "UPDATE turns SET lint_findings_json=?2 WHERE id=?1",
        params![turn_id, encoded],
    )?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn bind_message_citations(
    store: &VaultStore,
    turn_id: &str,
    attempt_id: &str,
    citations: &[VaultMessageCitation],
) -> Result<()> {
    let mut db = store.state_db().connect()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    turn_fence(&tx, turn_id, attempt_id)?;
    let message_id: String = tx.query_row(
        "SELECT id FROM messages WHERE turn_id=?1 AND role='assistant'",
        [turn_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "DELETE FROM message_citations WHERE message_id=?1",
        [&message_id],
    )?;
    for cit in citations {
        let kind = match cit.kind {
            RecordKind::Wiki => "wiki",
            RecordKind::Raw => "raw",
        };
        tx.execute(
            "INSERT OR REPLACE INTO message_citations(message_id, kind, target_id, cited_sha256, cited_rel_path)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![
                message_id,
                kind,
                cit.target_id,
                cit.cited_sha256,
                cit.cited_rel_path
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn get_conversation(
    store: &VaultStore,
    conversation_id: &str,
) -> Result<VaultConversation> {
    let db = store.state_db().connect()?;
    db.query_row(
        "SELECT id, title, collection_id, draft, summary, summary_through_seq, title_generated, created_at, updated_at
         FROM conversations WHERE id=?1",
        [conversation_id],
        |r| {
            Ok(VaultConversation {
                id: r.get(0)?,
                title: r.get(1)?,
                collection_id: r.get(2)?,
                draft: r.get(3)?,
                summary: r.get(4)?,
                summary_through_seq: r.get(5)?,
                title_generated: r.get::<_, i64>(6)? != 0,
                created_at: r.get(7)?,
                updated_at: r.get(8)?,
            })
        },
    )
    .optional()?
    .ok_or(VaultError::Unavailable)
}

pub(crate) fn history_snapshot(store: &VaultStore, turn_id: &str) -> Result<HistorySnapshot> {
    let db = store.state_db().connect()?;
    let (conv_id, current_seq): (String, i64) = db.query_row(
        "SELECT conversation_id, seq FROM messages WHERE turn_id=?1 AND role='user'",
        [turn_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (summary, through_seq): (String, i64) = db.query_row(
        "SELECT summary, summary_through_seq FROM conversations WHERE id=?1",
        [&conv_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut stmt = db.prepare(
        "SELECT seq, id, turn_id, role, text, status, created_at
         FROM messages
         WHERE conversation_id=?1 AND seq > ?2 AND seq < ?3
         ORDER BY seq ASC",
    )?;
    let messages = stmt
        .query_map(params![conv_id, through_seq, current_seq], |r| {
            Ok(serde_json::json!({
                "seq": r.get::<_, i64>(0)?,
                "id": r.get::<_, String>(1)?,
                "turn_id": r.get::<_, String>(2)?,
                "role": r.get::<_, String>(3)?,
                "text": r.get::<_, String>(4)?,
                "status": r.get::<_, String>(5)?,
                "created_at_ms": r.get::<_, i64>(6)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(HistorySnapshot {
        summary,
        summary_through_seq: through_seq,
        messages,
    })
}

pub(crate) fn save_conversation_summary(
    store: &VaultStore,
    conversation_id: &str,
    summary: &str,
    through_seq: i64,
) -> Result<()> {
    let db = store.state_db().connect()?;
    db.execute(
        "UPDATE conversations SET summary=?2, summary_through_seq=?3 WHERE id=?1 AND summary_through_seq < ?3",
        params![conversation_id, summary, through_seq],
    )?;
    Ok(())
}

pub(crate) fn read_conversation_page(
    store: &VaultStore,
    conversation_id: &str,
    after_seq: i64,
    limit: usize,
) -> Result<Vec<Value>> {
    let db = store.state_db().connect()?;
    let mut stmt = db.prepare(
        "SELECT seq, id, turn_id, role, text, status, created_at
         FROM messages
         WHERE conversation_id=?1 AND seq > ?2
         ORDER BY seq ASC
         LIMIT ?3",
    )?;
    let rows = stmt
        .query_map(
            params![conversation_id, after_seq, limit.clamp(1, 20) as i64],
            |r| {
                Ok(serde_json::json!({
                    "seq": r.get::<_, i64>(0)?,
                    "id": r.get::<_, String>(1)?,
                    "turn_id": r.get::<_, String>(2)?,
                    "role": r.get::<_, String>(3)?,
                    "text": r.get::<_, String>(4)?,
                    "status": r.get::<_, String>(5)?,
                    "created_at_ms": r.get::<_, i64>(6)?,
                }))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub(crate) fn user_message_in_conversation(
    store: &VaultStore,
    conversation_id: &str,
    message_id: &str,
) -> Result<Option<(String, i64)>> {
    let db = store.state_db().connect()?;
    Ok(db
        .query_row(
            "SELECT text, created_at FROM messages WHERE id=?1 AND conversation_id=?2 AND role='user'",
            params![message_id, conversation_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

pub(crate) fn save_generated_title(
    store: &VaultStore,
    conversation_id: &str,
    title: &str,
) -> Result<bool> {
    let clean = title.trim();
    if clean.is_empty() || clean.chars().count() > 80 {
        return Err(VaultError::Invalid);
    }
    let db = store.state_db().connect()?;
    let changed = db.execute(
        "UPDATE conversations SET title=?2, title_generated=1, updated_at=?3
         WHERE id=?1 AND title_generated=0",
        params![conversation_id, clean, now_ms()],
    )?;
    if changed > 0 {
        let _ = store
            .cache_db()
            .emit_ui_change("discussion", conversation_id, false);
    }
    Ok(changed > 0)
}

/// Rich message projection for `discussion_messages` IPC, combining messages, receipts,
/// rename-safe citations with `edited_since_cited`, and Lint proposals.
pub fn conversation_messages_rich(
    store: &VaultStore,
    conversation_id: &str,
) -> Result<Vec<RichVaultMessage>> {
    let base_messages = store.state_db().conversation_messages(conversation_id)?;
    let db = store.state_db().connect()?;
    let mut out = Vec::with_capacity(base_messages.len());
    for msg in base_messages {
        let (progress, followups, lint_findings, lint_has_more, receipts) = if msg.role
            == "assistant"
        {
            let row: Option<(Option<String>, String, Option<String>)> = db
                .query_row(
                    "SELECT progress, follow_ups, lint_findings_json FROM turns WHERE id=?1",
                    [&msg.turn_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (progress, followups_json, lint_json) = row.unwrap_or((None, "[]".into(), None));
            let followups: Vec<String> = serde_json::from_str(&followups_json).unwrap_or_default();
            let (lint_findings, lint_has_more) = match lint_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<LintTurnPayload>(s).ok())
            {
                Some(payload) => (payload.public_findings(), payload.has_more),
                None => (Vec::new(), false),
            };
            let receipts = store.turn_receipts(&msg.turn_id)?;
            (progress, followups, lint_findings, lint_has_more, receipts)
        } else {
            (None, Vec::new(), Vec::new(), false, Vec::new())
        };

        let mut resolved_cits = Vec::with_capacity(msg.citations.len());
        for cit in &msg.citations {
            resolved_cits.push(resolve_single_citation(store, cit));
        }

        out.push(RichVaultMessage {
            seq: msg.seq,
            id: msg.id,
            turn_id: msg.turn_id,
            conversation_id: msg.conversation_id,
            role: msg.role,
            text: msg.text,
            status: msg.status,
            error_code: msg.error_code,
            created_at: msg.created_at,
            progress,
            followups,
            receipts,
            citations: resolved_cits,
            lint_findings,
            lint_has_more,
        });
    }
    Ok(out)
}

fn resolve_single_citation(
    store: &VaultStore,
    cit: &VaultMessageCitation,
) -> ResolvedMessageCitation {
    match cit.kind {
        RecordKind::Wiki => match store.read_wiki_by_id(&cit.target_id) {
            Ok(detail) => {
                let edited = cit
                    .cited_sha256
                    .as_deref()
                    .is_some_and(|cited| cited != detail.content_sha256);
                ResolvedMessageCitation {
                    kind: RecordKind::Wiki,
                    target_id: cit.target_id.clone(),
                    rel_path: Some(detail.record_key.rel_path),
                    available: true,
                    edited_since_cited: edited,
                }
            }
            Err(VaultError::CloudFileUnavailable) => {
                let rel_path = store
                    .cache_db()
                    .resolve_wiki_path_by_id(&cit.target_id)
                    .ok()
                    .flatten()
                    .or_else(|| cit.cited_rel_path.clone());
                ResolvedMessageCitation {
                    kind: RecordKind::Wiki,
                    target_id: cit.target_id.clone(),
                    rel_path,
                    available: true,
                    edited_since_cited: false,
                }
            }
            Err(_) => ResolvedMessageCitation {
                kind: RecordKind::Wiki,
                target_id: cit.target_id.clone(),
                rel_path: cit.cited_rel_path.clone(),
                available: false,
                edited_since_cited: false,
            },
        },
        RecordKind::Raw => match store.read_raw(&cit.target_id) {
            Ok(detail) => ResolvedMessageCitation {
                kind: RecordKind::Raw,
                target_id: cit.target_id.clone(),
                rel_path: Some(detail.record_key.rel_path),
                available: true,
                edited_since_cited: false,
            },
            Err(VaultError::CloudFileUnavailable) => {
                let rel_path = store
                    .cache_db()
                    .resolve_raw_path_by_id(&cit.target_id)
                    .ok()
                    .flatten()
                    .or_else(|| cit.cited_rel_path.clone());
                ResolvedMessageCitation {
                    kind: RecordKind::Raw,
                    target_id: cit.target_id.clone(),
                    rel_path,
                    available: true,
                    edited_since_cited: false,
                }
            }
            Err(_) => ResolvedMessageCitation {
                kind: RecordKind::Raw,
                target_id: cit.target_id.clone(),
                rel_path: cit.cited_rel_path.clone(),
                available: false,
                edited_since_cited: false,
            },
        },
    }
}

/// Resolve a clicked citation (`memivy://wiki/<page_id>` or `memivy://raw/<raw_id>`) from a
/// stored chat message into full preview evidence with `edited_since_cited`.
pub fn resolve_citation_evidence(
    store: &VaultStore,
    message_id: &str,
    kind: RecordKind,
    target_id: &str,
) -> Result<super::discussion::CitationEvidence> {
    let db = store.state_db().connect()?;
    let kind_s = match kind {
        RecordKind::Wiki => "wiki",
        RecordKind::Raw => "raw",
    };
    let stored: Option<(Option<String>, Option<String>)> = db
        .query_row(
            "SELECT cited_sha256, cited_rel_path FROM message_citations
             WHERE message_id=?1 AND kind=?2 AND target_id=?3",
            params![message_id, kind_s, target_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let cited_sha256 = stored.and_then(|(sha, _)| sha);

    match kind {
        RecordKind::Wiki => {
            let detail = store.read_wiki_by_id(target_id)?;
            let edited_since_cited = cited_sha256
                .as_deref()
                .is_some_and(|sha| sha != detail.content_sha256);
            Ok(super::discussion::CitationEvidence {
                kind: RecordKind::Wiki,
                target_id: target_id.to_owned(),
                rel_path: detail.record_key.rel_path,
                title: detail.title,
                text: detail.body,
                truncated: false,
                recorded_at: detail.updated_at,
                current: !edited_since_cited,
                edited_since_cited,
                start: 0,
            })
        }
        RecordKind::Raw => {
            let detail = store.read_raw(target_id)?;
            let title = detail
                .frontmatter
                .title
                .clone()
                .or(detail.frontmatter.file_name.clone())
                .unwrap_or_else(|| detail.record_key.id.clone());
            Ok(super::discussion::CitationEvidence {
                kind: RecordKind::Raw,
                target_id: target_id.to_owned(),
                rel_path: detail.record_key.rel_path,
                title,
                text: detail.body,
                truncated: false,
                recorded_at: detail.created_at,
                current: true,
                edited_since_cited: false,
                start: 0,
            })
        }
    }
}
