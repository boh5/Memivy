//! Bounded streaming tool loop, full-read proofs, oldest-first wire compaction,
//! and strict-schema argument diagnostics shared by Ingest, Query, and Lint.
use crate::model::{
    self, AssistantContent, Message, ModelConfig, ProbeError, ToolCall, ToolDefinition,
    ToolResultContent, UserContent, tools,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

pub const OUTPUT_RESERVE: usize = 8_192;
pub const CONTEXT_BUDGET_CAP: usize = 65_536;
const MAX_DIAGNOSTIC_ISSUES: usize = 4;

/// Proof that a character span `[start, end)` of `rel_path` at `content_sha256`
/// (total length `total_chars`) was visible to the model in the request producing a tool call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageReadProof {
    pub rel_path: String,
    pub page_id: String,
    pub content_sha256: String,
    pub start: usize,
    pub end: usize,
    pub total_chars: usize,
}

/// Proof that an immutable `raw/` file was visible in the request producing a tool call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawReadProof {
    pub raw_path: String,
    pub raw_id: String,
}

/// Durable execution checkpoint wrapping `rig-core`'s `Message` plus read-visibility proofs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    #[serde(flatten)]
    pub message: Message,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "_memivy_page_reads"
    )]
    pub page_reads: Option<Vec<PageReadProof>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "_memivy_raw_reads"
    )]
    pub raw_reads: Option<Vec<RawReadProof>>,
}

impl From<Message> for Checkpoint {
    fn from(message: Message) -> Self {
        Self {
            message,
            page_reads: None,
            raw_reads: None,
        }
    }
}

pub fn encode_checkpoints(messages: &[Checkpoint]) -> Result<Vec<Value>, ProbeError> {
    messages
        .iter()
        .map(|m| serde_json::to_value(m).map_err(|_| ProbeError::InvalidResponse))
        .collect()
}

pub fn decode_checkpoints(values: &[Value]) -> Result<Vec<Checkpoint>, ProbeError> {
    values
        .iter()
        .map(|v| serde_json::from_value(v.clone()).map_err(|_| ProbeError::InvalidResponse))
        .collect()
}

pub fn message_calls(message: &Message) -> impl Iterator<Item = &ToolCall> {
    let content = match message {
        Message::Assistant { content, .. } => content.as_slice(),
        _ => &[],
    };
    content.iter().filter_map(|c| match c {
        AssistantContent::ToolCall(call) => Some(call),
        _ => None,
    })
}

pub fn message_answered(message: &Message, call: &ToolCall) -> bool {
    matches!(
        message,
        Message::User { content }
            if content.iter().any(|c| matches!(c, UserContent::ToolResult(r) if r.call == call.id))
    )
}

fn is_tool_result_message(message: &Message) -> bool {
    matches!(
        message,
        Message::User { content }
            if content.iter().any(|c| matches!(c, UserContent::ToolResult(_)))
    )
}

pub fn tool_result_checkpoint(call: &ToolCall, value: &Value) -> Checkpoint {
    model::tool_result(call, value).into()
}

pub fn context_texts(message: &Message) -> Vec<&str> {
    let Message::User { content } = message else {
        return vec![];
    };
    content
        .iter()
        .flat_map(|c| match c {
            UserContent::Text(t) => vec![t.text.as_str()],
            UserContent::ToolResult(result) => result
                .content
                .iter()
                .filter_map(|part| match part {
                    ToolResultContent::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect(),
            _ => vec![],
        })
        .collect()
}

fn edit_context_texts(message: &mut Message, mut edit: impl FnMut(&mut String)) {
    if let Message::User { content } = message {
        for part in content {
            match part {
                UserContent::Text(t) => edit(&mut t.text),
                UserContent::ToolResult(result) => {
                    for part in &mut result.content {
                        if let ToolResultContent::Text(t) = part {
                            edit(&mut t.text);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// Collect page and raw read proofs directly from the actual wire messages sent to the model.
pub fn collect_read_proofs(messages: &[Message]) -> (Vec<PageReadProof>, Vec<RawReadProof>) {
    fn walk(value: &Value, pages: &mut Vec<PageReadProof>, raws: &mut Vec<RawReadProof>) {
        match value {
            Value::Object(map) => {
                if let (
                    Some(rel_path),
                    Some(page_id),
                    Some(sha),
                    Some(start),
                    Some(end),
                    Some(total),
                ) = (
                    map.get("rel_path").and_then(Value::as_str),
                    map.get("page_id").and_then(Value::as_str),
                    map.get("content_sha256").and_then(Value::as_str),
                    map.get("read_start").and_then(Value::as_u64),
                    map.get("read_end").and_then(Value::as_u64),
                    map.get("total_chars").and_then(Value::as_u64),
                ) && map.get("body").and_then(Value::as_str).is_some()
                {
                    pages.push(PageReadProof {
                        rel_path: rel_path.to_owned(),
                        page_id: page_id.to_owned(),
                        content_sha256: sha.to_owned(),
                        start: start as usize,
                        end: end as usize,
                        total_chars: total as usize,
                    });
                }
                if let (Some(raw_path), Some(raw_id)) = (
                    map.get("raw_path")
                        .or_else(|| map.get("rel_path"))
                        .and_then(Value::as_str),
                    map.get("raw_id").and_then(Value::as_str),
                ) && map.get("raw_read_ok").and_then(Value::as_bool) == Some(true)
                {
                    raws.push(RawReadProof {
                        raw_path: raw_path.to_owned(),
                        raw_id: raw_id.to_owned(),
                    });
                }
                for child in map.values() {
                    walk(child, pages, raws);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, pages, raws);
                }
            }
            _ => {}
        }
    }
    let mut pages = Vec::new();
    let mut raws = Vec::new();
    for msg in messages {
        for text in context_texts(msg) {
            if let Ok(val) = serde_json::from_str::<Value>(text) {
                walk(&val, &mut pages, &mut raws);
            }
        }
    }
    (pages, raws)
}

/// Shared per-turn evidence tracker used identically by both HTTP API tool loops
/// and ephemeral local-CLI MCP turns. Tracks read proofs (full-body read spans &
/// `raw_read` records) and citation catalogs (read + committed page/raw targets).
#[derive(Clone, Debug, Default)]
pub struct TurnEvidenceTracker {
    page_reads: Vec<PageReadProof>,
    raw_reads: Vec<RawReadProof>,
    catalog_pages: std::collections::HashMap<String, (String, String)>,
    catalog_raws: std::collections::HashMap<String, String>,
}

impl TurnEvidenceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_value(&mut self, value: &Value) {
        let mut pages = Vec::new();
        let mut raws = Vec::new();
        walk_read_proofs(value, &mut pages, &mut raws);
        for item in &pages {
            self.catalog_pages.insert(
                item.page_id.clone(),
                (item.rel_path.clone(), item.content_sha256.clone()),
            );
        }
        for item in &raws {
            self.catalog_raws
                .insert(item.raw_id.clone(), item.raw_path.clone());
        }
        self.page_reads.extend(pages);
        self.raw_reads.extend(raws);
        walk_commit_catalog(value, &mut self.catalog_pages, &mut self.catalog_raws);
    }

    pub fn from_protocol_for_call(protocol: &[Value], call_id: &str) -> Self {
        let mut tracker = Self::new();
        let Ok(checkpoints) = decode_checkpoints(protocol) else {
            return tracker;
        };
        let mut owners = checkpoints
            .iter()
            .filter(|cp| message_calls(&cp.message).any(|c| c.id.as_str() == call_id));
        let Some(owner) = owners.next() else {
            return tracker;
        };
        if owners.next().is_some() {
            return tracker;
        }
        if let Some(proofs) = owner.page_reads.as_ref() {
            tracker.page_reads = proofs.clone();
        }
        for cp in &checkpoints {
            if let Some(reads) = cp.raw_reads.as_ref() {
                tracker.raw_reads.extend(reads.iter().cloned());
            }
        }
        tracker
    }

    pub fn from_protocol_all(protocol: &[Value]) -> Self {
        let mut tracker = Self::new();
        let (pages, raws) = collect_turn_evidence_catalog(protocol);
        tracker.catalog_pages = pages;
        tracker.catalog_raws = raws;
        if let Ok(checkpoints) = decode_checkpoints(protocol) {
            for cp in checkpoints {
                if let Some(reads) = cp.page_reads {
                    tracker.page_reads.extend(reads);
                }
                if let Some(reads) = cp.raw_reads {
                    tracker.raw_reads.extend(reads);
                }
            }
        }
        tracker
    }

    pub fn page_fully_read(&self, rel_path: &str, expected_sha256: &str) -> bool {
        let matching: Vec<&PageReadProof> = self
            .page_reads
            .iter()
            .filter(|p| p.rel_path == rel_path && p.content_sha256 == expected_sha256)
            .collect();
        let Some(first) = matching.first() else {
            return false;
        };
        let total = first.total_chars;
        if total == 0 {
            return true;
        }
        let mut spans: Vec<(usize, usize)> = matching.iter().map(|p| (p.start, p.end)).collect();
        spans.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (s, e) in spans {
            if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        merged == [(0, total)]
    }

    pub fn raw_was_read(&self, raw_ref: &str) -> bool {
        self.raw_reads
            .iter()
            .any(|r| r.raw_path == raw_ref || r.raw_id == raw_ref)
    }

    pub fn evidence_catalog(
        &self,
    ) -> (
        std::collections::HashMap<String, (String, String)>,
        std::collections::HashMap<String, String>,
    ) {
        (self.catalog_pages.clone(), self.catalog_raws.clone())
    }
}

fn walk_read_proofs(v: &Value, pages: &mut Vec<PageReadProof>, raws: &mut Vec<RawReadProof>) {
    match v {
        Value::Object(map) => {
            if let (Some(rp), Some(pid), Some(sha), Some(start), Some(end), Some(total)) = (
                map.get("rel_path").and_then(Value::as_str),
                map.get("page_id").and_then(Value::as_str),
                map.get("content_sha256").and_then(Value::as_str),
                map.get("read_start").and_then(Value::as_u64),
                map.get("read_end").and_then(Value::as_u64),
                map.get("total_chars").and_then(Value::as_u64),
            ) {
                pages.push(PageReadProof {
                    rel_path: rp.to_owned(),
                    page_id: pid.to_owned(),
                    content_sha256: sha.to_owned(),
                    start: start as usize,
                    end: end as usize,
                    total_chars: total as usize,
                });
            }
            if let (Some(rid), Some(rpath)) = (
                map.get("raw_id").and_then(Value::as_str),
                map.get("raw_path")
                    .or_else(|| map.get("rel_path"))
                    .and_then(Value::as_str),
            ) && map.get("raw_read_ok").and_then(Value::as_bool) == Some(true)
            {
                raws.push(RawReadProof {
                    raw_id: rid.to_owned(),
                    raw_path: rpath.to_owned(),
                });
            }
            for child in map.values() {
                walk_read_proofs(child, pages, raws);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk_read_proofs(item, pages, raws);
            }
        }
        _ => {}
    }
}

fn walk_commit_catalog(
    v: &Value,
    pages: &mut std::collections::HashMap<String, (String, String)>,
    raws: &mut std::collections::HashMap<String, String>,
) {
    match v {
        Value::Object(map) => {
            if let (Some(pid), Some(rp), Some(sha)) = (
                map.get("page_id").and_then(Value::as_str),
                map.get("rel_path").and_then(Value::as_str),
                map.get("content_sha256").and_then(Value::as_str),
            ) {
                pages.insert(pid.to_owned(), (rp.to_owned(), sha.to_owned()));
            }
            if let (Some(rid), Some(rp)) = (
                map.get("raw_id").and_then(Value::as_str),
                map.get("raw_path")
                    .or_else(|| map.get("rel_path"))
                    .and_then(Value::as_str),
            ) && rp.starts_with("raw/")
            {
                raws.insert(rid.to_owned(), rp.to_owned());
            }
            for child in map.values() {
                walk_commit_catalog(child, pages, raws);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk_commit_catalog(item, pages, raws);
            }
        }
        _ => {}
    }
}

/// Verify that the producing request for `call_id` saw the COMPLETE current body `[0..total_chars]`
/// of `rel_path` at `expected_sha256`.
pub fn page_fully_read_for_call(
    protocol: &[Value],
    call_id: &str,
    rel_path: &str,
    expected_sha256: &str,
) -> bool {
    TurnEvidenceTracker::from_protocol_for_call(protocol, call_id)
        .page_fully_read(rel_path, expected_sha256)
}

/// Verify that `raw_ref` (either `raw_path` or `raw_id`) was read in the producing request
/// for `call_id` (or anywhere earlier in the turn's checkpoints).
pub fn raw_was_read_in_protocol(protocol: &[Value], raw_ref: &str) -> bool {
    let Ok(checkpoints) = decode_checkpoints(protocol) else {
        return false;
    };
    checkpoints.iter().any(|cp| {
        cp.raw_reads.as_ref().is_some_and(|reads| {
            reads
                .iter()
                .any(|r| r.raw_path == raw_ref || r.raw_id == raw_ref)
        })
    })
}

/// Collect all `(page_id, rel_path, content_sha256)` and `(raw_id, raw_path)` seen or created
/// across the entire turn so citations in the final answer can be verified & bound safely.
pub fn collect_turn_evidence_catalog(
    protocol: &[Value],
) -> (
    std::collections::HashMap<String, (String, String)>, // page_id -> (rel_path, sha256)
    std::collections::HashMap<String, String>,           // raw_id -> raw_path
) {
    let mut pages = std::collections::HashMap::new();
    let mut raws = std::collections::HashMap::new();
    if let Ok(checkpoints) = decode_checkpoints(protocol) {
        let msgs: Vec<Message> = checkpoints.iter().map(|c| c.message.clone()).collect();
        let (p, r) = collect_read_proofs(&msgs);
        for item in p {
            pages.insert(item.page_id, (item.rel_path, item.content_sha256));
        }
        for item in r {
            raws.insert(item.raw_id, item.raw_path);
        }
        for msg in &msgs {
            for txt in context_texts(msg) {
                if let Ok(val) = serde_json::from_str::<Value>(txt) {
                    walk_commit_catalog(&val, &mut pages, &mut raws);
                }
            }
        }
    }
    (pages, raws)
}

pub struct LoopConfig {
    pub max_steps: usize,
    pub timeout: Duration,
    pub max_wire_bytes: usize,
}

pub enum LoopEvent<'a> {
    Text(&'a str),
    Checkpoint(&'a [Value]),
    BeforeRequest(&'a mut Vec<Message>),
    Tool(&'a ToolCall),
}

pub enum LoopReply {
    Continue,
    Tool(Value),
    /// Terminate the loop cleanly after recording the tool result (used by Ingest after atomic commit).
    StopWithTool(Value),
}

pub fn effective_wire_budget(
    config: &ModelConfig,
    defs: &[ToolDefinition],
    requested_cap: usize,
) -> Result<usize, ProbeError> {
    let reserve =
        (config.max_output_tokens.unwrap_or(OUTPUT_RESERVE as u32) as usize).max(OUTPUT_RESERVE);
    let defs_bytes = serde_json::to_vec(defs)
        .map_err(|_| ProbeError::InvalidResponse)?
        .len();
    let cap = requested_cap.max(CONTEXT_BUDGET_CAP);
    cap.checked_sub(reserve + defs_bytes + 1024)
        .map(|avail| avail.min(requested_cap))
        .ok_or(ProbeError::TooLarge)
}

pub fn is_read_only_wiki_tool(name: &str) -> bool {
    matches!(
        name,
        "wiki_read_index" | "wiki_read_pages" | "wiki_search" | "raw_read" | "read_conversation"
    )
}

/// Bounded streaming tool loop with restart replay, oldest-first compaction, and read proofs.
pub async fn run_tool_loop(
    config: &ModelConfig,
    initial_messages: Vec<Value>,
    tool_defs: &[ToolDefinition],
    loop_cfg: LoopConfig,
    mut callback: impl FnMut(LoopEvent<'_>) -> Result<LoopReply, ProbeError>,
) -> Result<Vec<Value>, ProbeError> {
    let mut messages = decode_checkpoints(&initial_messages)?;
    let budget = effective_wire_budget(config, tool_defs, loop_cfg.max_wire_bytes)?;
    let deadline = tokio::time::Instant::now() + loop_cfg.timeout;

    // Replay any unanswered tool calls already recorded in `initial_messages` (restart/resume).
    if let Some(index) = messages
        .iter()
        .rposition(|m| matches!(m.message, Message::Assistant { .. }))
    {
        let calls: Vec<_> = message_calls(&messages[index].message).cloned().collect();
        if calls.is_empty() && index + 1 == messages.len() {
            return encode_checkpoints(&messages);
        }
        for call in calls {
            if messages[index + 1..]
                .iter()
                .any(|m| message_answered(&m.message, &call))
            {
                continue;
            }
            let (result, stop_now) = match callback(LoopEvent::Tool(&call))? {
                LoopReply::Tool(res) => (res, false),
                LoopReply::StopWithTool(res) => (res, true),
                LoopReply::Continue => return Err(ProbeError::InvalidResponse),
            };
            messages.push(tool_result_checkpoint(&call, &result));
            let encoded = encode_checkpoints(&messages)?;
            callback(LoopEvent::Checkpoint(&encoded))?;
            if stop_now {
                return Ok(encoded);
            }
        }
    }

    for _ in 0..loop_cfg.max_steps {
        let mut wire: Vec<Message> = messages.iter().map(|m| m.message.clone()).collect();
        callback(LoopEvent::BeforeRequest(&mut wire))?;
        compact_wire_for_budget(&mut wire, budget);
        if json!(&wire).to_string().len() > budget {
            return Err(ProbeError::TooLarge);
        }
        let (page_reads, raw_reads) = collect_read_proofs(&wire);

        let needs_separator = messages
            .iter()
            .rev()
            .find_map(|m| match &m.message {
                Message::Assistant { content, .. } => Some(
                    content
                        .iter()
                        .any(|p| matches!(p, AssistantContent::Text(t) if !t.text.is_empty())),
                ),
                _ => None,
            })
            .unwrap_or(false);
        let mut first_text = true;

        let turn = tokio::time::timeout_at(
            deadline,
            tools::stream_turn(config, &wire, tool_defs, |delta| {
                if let tools::StreamDelta::Text(text) = delta {
                    if first_text && needs_separator {
                        callback(LoopEvent::Text("\n\n"))?;
                    }
                    first_text = false;
                    callback(LoopEvent::Text(&text.text))?;
                }
                Ok(())
            }),
        )
        .await
        .map_err(|_| ProbeError::Network)??;

        let assistant_msg = model::assistant(turn);
        let calls: Vec<_> = message_calls(&assistant_msg).cloned().collect();
        let has_calls = !calls.is_empty();
        messages.push(Checkpoint {
            message: assistant_msg,
            page_reads: has_calls.then_some(page_reads),
            raw_reads: has_calls.then_some(raw_reads),
        });
        let encoded = encode_checkpoints(&messages)?;
        callback(LoopEvent::Checkpoint(&encoded))?;
        if !has_calls {
            return Ok(encoded);
        }

        for call in calls {
            let (result, stop_now) = match callback(LoopEvent::Tool(&call))? {
                LoopReply::Tool(res) => (res, false),
                LoopReply::StopWithTool(res) => (res, true),
                LoopReply::Continue => return Err(ProbeError::InvalidResponse),
            };
            messages.push(tool_result_checkpoint(&call, &result));
            let encoded = encode_checkpoints(&messages)?;
            callback(LoopEvent::Checkpoint(&encoded))?;
            if stop_now {
                return Ok(encoded);
            }
        }
    }
    Err(ProbeError::TooLarge)
}

fn compact_wire_for_budget(wire: &mut Vec<Message>, budget: usize) {
    let mut index = 0;
    while json!(&*wire).to_string().len() > budget {
        let tail_start = wire
            .iter()
            .rposition(|m| matches!(m, Message::Assistant { .. }))
            .unwrap_or_else(|| wire.len().saturating_sub(1));
        if index >= tail_start {
            break;
        }
        if matches!(wire[index], Message::Assistant { .. }) {
            let calls: Vec<_> = message_calls(&wire[index]).cloned().collect();
            let mut end = index;
            while end + 1 < tail_start
                && calls
                    .iter()
                    .any(|call| message_answered(&wire[end + 1], call))
            {
                end += 1;
            }
            let read_calls: Vec<_> = calls
                .iter()
                .filter(|c| is_read_only_wiki_tool(&c.function.name))
                .cloned()
                .collect();
            for res_idx in (index + 1)..=end {
                if json!(&*wire).to_string().len() <= budget {
                    return;
                }
                if is_tool_result_message(&wire[res_idx])
                    && let Some(call) = read_calls
                        .iter()
                        .find(|c| message_answered(&wire[res_idx], c))
                {
                    edit_context_texts(&mut wire[res_idx], |content| {
                        let omitted = json!({
                            "omitted_for_budget": true,
                            "read_again": {"name": call.function.name, "arguments": call.function.arguments},
                            "note": "Earlier read result omitted for budget. Call the read tool again if needed before citing or editing."
                        })
                        .to_string();
                        if omitted.len() < content.len() {
                            *content = omitted;
                        }
                    });
                }
            }
            index = end + 1;
        } else {
            index += 1;
        }
    }
}

/// Actionable strict-schema diagnostics so weak/mid-tier BYOM models self-correct malformed calls.
pub fn diagnose_tool_arguments(
    definitions: &[ToolDefinition],
    name: &str,
    arguments: &Value,
) -> Option<String> {
    let Some(definition) = definitions.iter().find(|d| d.name == name) else {
        let names: Vec<&str> = definitions.iter().map(|d| d.name.as_str()).collect();
        return Some(format!(
            "Unknown tool '{name}'. Available tools: {}.",
            names.join(", ")
        ));
    };
    let mut issues = Vec::new();
    validate_schema_value("", &definition.parameters, arguments, &mut issues);
    if issues.is_empty() {
        return None;
    }
    issues.truncate(MAX_DIAGNOSTIC_ISSUES);
    Some(format!(
        "Invalid arguments for '{name}': {}.",
        issues.join("; ")
    ))
}

fn validate_schema_value(path: &str, schema: &Value, value: &Value, issues: &mut Vec<String>) {
    if issues.len() >= MAX_DIAGNOSTIC_ISSUES {
        return;
    }
    let label = if path.is_empty() {
        "arguments".to_owned()
    } else {
        format!("'{path}'")
    };
    let types: Vec<&str> = match schema.get("type") {
        Some(Value::String(t)) => vec![t.as_str()],
        Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    if !types.is_empty()
        && !types.iter().any(|t| match *t {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => true,
        })
    {
        issues.push(format!("{label} must be one of [{}]", types.join(", ")));
        return;
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        let choices: Vec<String> = allowed.iter().map(Value::to_string).collect();
        issues.push(format!("{label} must be one of [{}]", choices.join(", ")));
        return;
    }
    match value {
        Value::Object(obj) => {
            let props = schema.get("properties").and_then(Value::as_object);
            if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false)
                && let Some(props) = props
            {
                for key in obj.keys() {
                    if !props.contains_key(key) {
                        issues.push(format!("unknown field '{key}' in {label}"));
                        if issues.len() >= MAX_DIAGNOSTIC_ISSUES {
                            return;
                        }
                    }
                }
            }
            if let Some(required) = schema.get("required").and_then(Value::as_array) {
                for key in required.iter().filter_map(Value::as_str) {
                    if !obj.contains_key(key) {
                        let p = if path.is_empty() {
                            key.to_owned()
                        } else {
                            format!("{path}.{key}")
                        };
                        issues.push(format!("missing required field '{p}'"));
                        if issues.len() >= MAX_DIAGNOSTIC_ISSUES {
                            return;
                        }
                    }
                }
            }
            if let Some(props) = props {
                for (key, prop_schema) in props {
                    if let Some(child) = obj.get(key) {
                        let child_path = if path.is_empty() {
                            key.clone()
                        } else {
                            format!("{path}.{key}")
                        };
                        validate_schema_value(&child_path, prop_schema, child, issues);
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
                && (items.len() as u64) < min
            {
                issues.push(format!(
                    "{label} must contain at least {min} item(s), got {}",
                    items.len()
                ));
            }
            if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
                && (items.len() as u64) > max
            {
                issues.push(format!(
                    "{label} must contain at most {max} item(s), got {}",
                    items.len()
                ));
            }
            if let Some(item_schema) = schema.get("items") {
                for (idx, item) in items.iter().enumerate() {
                    validate_schema_value(&format!("{path}[{idx}]"), item_schema, item, issues);
                }
            }
        }
        Value::Number(num) => {
            if let Some(v) = num.as_i64() {
                if let Some(min) = schema.get("minimum").and_then(Value::as_i64)
                    && v < min
                {
                    issues.push(format!("{label} must be >= {min}, got {v}"));
                }
                if let Some(max) = schema.get("maximum").and_then(Value::as_i64)
                    && v > max
                {
                    issues.push(format!("{label} must be <= {max}, got {v}"));
                }
            }
        }
        _ => {}
    }
}
