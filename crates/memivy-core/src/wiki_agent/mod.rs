//! Zero-RAG LLM Wiki Agent workflows built directly on `VaultStore`.
//!
//! Three bounded loops share flat `.with_strict_tools()`-safe tool contracts,
//! prompt-cacheable `index.md` prefixes, and atomic 2PC undoable receipts:
//! - **Ingest (`ingest`)**: `<100ms` raw save -> 3s burst coalescer -> single-pass compile (1-2 pages).
//! - **Query / Discussion (`discussion`)**: Tier-1/Tier-2 `index.md` -> batch full-page reads -> FTS5 / `raw/` verification -> raw-first wiki updates + rename-safe `memivy://` citations.
//! - **Lint (`lint`)**: 0-token structural pre-scan -> bounded incremental proposals (`lint_propose_finding`) -> user-confirmed atomic staged apply with conflict reporting.
pub mod discussion;
pub mod ingest;
pub mod lint;
pub mod protocol;
pub mod state;
pub mod tools;

pub use discussion::{
    CitationEvidence, ContextExportItem, ContextExportSource, DiscussionOptions, DiscussionUpdate,
    WikiContextExportResult, WikiContextSelection, WikiContextSnapshot, compress_history,
    generate_followups, generate_title, organize_context_export, prepare_wiki_context_export,
    run_discussion,
};
pub use ingest::{
    BatchIngestOutcome, BatchIngestProgress, IngestCoalescer, IngestOutcome, IngestStatus,
    run_batch_ingest, run_ingest,
};
pub use lint::{
    LintApplyResult, LintFinding, LintFindingKind, LintFindingStatus, LintPreScan,
    LintResolutionMode, LintRunOutcome, LintSeverity, LintTurnPayload, StoredLintFinding,
    apply_lint_findings, prescan_vault, run_lint,
};
pub use state::{
    HistorySnapshot, ResolvedMessageCitation, RichVaultMessage, TurnExecution, TurnOperation,
    begin_turn, cancel_turn, conversation_messages_rich, interrupt_stale_turns,
    resolve_citation_evidence, retry_turn, stop_turn, turn_execution,
};

use crate::{
    fs_util::normalize_rel_path,
    model::{Message, ProbeError, Provider},
    vault::{RawNoteDetail, VaultError, VaultStore, WikiPageDetail},
};

pub const APPEND_MAX_PAGE_CHARS: usize = 6_000;
pub const INGEST_MAX_SHRINK_PERCENT: usize = 25;
pub const INGEST_MAX_SHRINK_MIN_CHARS: usize = 200;
pub const INGEST_MAX_OPS: usize = 2;
pub const INGEST_BATCH_MAX_OPS: usize = 3;
pub const QUERY_MAX_WRITE_OPS: usize = 3;
pub const MAX_INGEST_STEPS: usize = 3;
pub const MAX_INGEST_BATCH_STEPS: usize = 4;
pub const MAX_QUERY_STEPS: usize = 12;
pub const MAX_LINT_STEPS: usize = 10;
pub const MAX_LINT_FINDINGS: usize = 5;

/// Unified failure classification for Wiki Agent loops (display omits raw user content/keys).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AgentFailure {
    #[error("Model request timed out or failed to connect")]
    Network,
    #[error("Model authentication failed")]
    Authentication,
    #[error("Model provider rate limit exceeded")]
    RateLimit,
    #[error("Model returned an invalid or unexpected response")]
    InvalidAnswer,
    #[error("Required vault record or source is unavailable")]
    SourceUnavailable,
    #[error("Model does not support the required tool protocol")]
    ToolsUnsupported,
    #[error("Request exceeded the allowed context or step budget")]
    Budget,
    #[error("Vault conflict prevented committing changes")]
    Conflict,
    #[error("A required file is stored in iCloud Drive and not downloaded locally")]
    CloudFileUnavailable,
    #[error("The configured local CLI tool could not be found")]
    CliNotFound,
    #[error("The local CLI tool is not signed in")]
    CliAuthRequired,
    #[error("The local CLI tool attempted an unauthorized built-in tool call")]
    CliSecurityViolation,
    #[error("The operation was cancelled")]
    Cancelled,
}

impl AgentFailure {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Authentication => "authentication",
            Self::RateLimit => "rate_limit",
            Self::InvalidAnswer => "invalid_answer",
            Self::SourceUnavailable => "source_unavailable",
            Self::ToolsUnsupported => "tools_unsupported",
            Self::Budget => "agent_budget",
            Self::Conflict => "conflict",
            Self::CloudFileUnavailable => "cloud_file_unavailable",
            Self::CliNotFound => "cli_not_found",
            Self::CliAuthRequired => "cli_auth_required",
            Self::CliSecurityViolation => "cli_security_violation",
            Self::Cancelled => "cancelled",
        }
    }
}

impl From<ProbeError> for AgentFailure {
    fn from(error: ProbeError) -> Self {
        match error {
            ProbeError::Network | ProbeError::Status(500..=599) => Self::Network,
            ProbeError::Status(401 | 403) => Self::Authentication,
            ProbeError::Status(429) => Self::RateLimit,
            ProbeError::ToolsUnsupported => Self::ToolsUnsupported,
            ProbeError::TooLarge | ProbeError::Truncated => Self::Budget,
            ProbeError::CliNotFound => Self::CliNotFound,
            ProbeError::CliAuthRequired => Self::CliAuthRequired,
            ProbeError::CliSecurityViolation => Self::CliSecurityViolation,
            ProbeError::Cancelled => Self::Cancelled,
            _ => Self::InvalidAnswer,
        }
    }
}

impl From<VaultError> for AgentFailure {
    fn from(error: VaultError) -> Self {
        match error {
            VaultError::Conflict | VaultError::RequestConflict => Self::Conflict,
            VaultError::CloudFileUnavailable => Self::CloudFileUnavailable,
            VaultError::Unavailable => Self::SourceUnavailable,
            VaultError::SearchBudget => Self::Budget,
            _ => Self::InvalidAnswer,
        }
    }
}

/// Build provider-aware prompt-cacheable leading system messages:
/// - **Anthropic**: 2 leading `Message::System` blocks (`Block 1` static instructions +
///   `Block 2` deterministic `index.md`), pairing with `rig-core`'s `.with_prompt_caching()`
///   and `transport.rs`'s `system[0]` guard for exact `<= 4` cache breakpoints.
/// - **OpenAI / Gemini / Ollama**: single concatenated leading `Message::System` so gateways
///   that reject multiple system messages stay 100% compatible while keeping a stable prefix.
pub fn build_system_messages(
    provider: Provider,
    static_instruction: &str,
    catalog_block: &str,
) -> Vec<Message> {
    if catalog_block.trim().is_empty() {
        return vec![Message::system(static_instruction)];
    }
    match provider {
        Provider::Anthropic => vec![
            Message::system(static_instruction),
            Message::system(catalog_block),
        ],
        Provider::OpenaiCompatible | Provider::OpenaiResponses | Provider::Gemini => {
            vec![Message::system(format!(
                "{static_instruction}\n\n{catalog_block}"
            ))]
        }
    }
}

/// Resolve either a canonical `wiki/...md` path or a `page_id` (`pg_...` / `ext:...`).
pub(crate) fn resolve_wiki_ref(
    store: &VaultStore,
    reference: &str,
) -> crate::vault::Result<WikiPageDetail> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err(VaultError::Invalid);
    }
    if let Ok(norm) = normalize_rel_path(trimmed)
        && norm.starts_with("wiki/")
        && let Ok(detail) = store.read_wiki(&norm)
    {
        return Ok(detail);
    }
    if let Ok(detail) = store.read_wiki_by_id(trimmed) {
        return Ok(detail);
    }
    if let Ok(norm) = normalize_rel_path(trimmed) {
        return store.read_wiki(&norm);
    }
    Err(VaultError::Unavailable)
}

/// Resolve either a `raw_id` (`YYYY-MM-DD-HHMMSS-<6char>`) or a vault-relative `raw/...md` path.
pub(crate) fn resolve_raw_ref(
    store: &VaultStore,
    reference: &str,
) -> crate::vault::Result<RawNoteDetail> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err(VaultError::Invalid);
    }
    if let Ok(detail) = store.read_raw(trimmed) {
        return Ok(detail);
    }
    if let Ok(norm) = normalize_rel_path(trimmed)
        && norm.starts_with("raw/")
    {
        // Try filename stem first (standard bijective raw_id).
        if let Some(stem) = norm
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".md"))
            && let Ok(detail) = store.read_raw(stem)
        {
            return Ok(detail);
        }
        // Fallback for Finder-dropped raw files whose filename differs from `raw_id`.
        let db = store.cache_db().connect()?;
        let found: Option<String> = rusqlite::OptionalExtension::optional(db.query_row(
            "SELECT raw_id FROM raw_files WHERE rel_path=?1",
            [&norm],
            |r| r.get(0),
        ))?;
        if let Some(raw_id) = found {
            return store.read_raw(&raw_id);
        }
    }
    Err(VaultError::Unavailable)
}

pub(crate) fn wiki_citation_url(page_id: &str) -> String {
    format!("memivy://wiki/{page_id}")
}

pub(crate) fn raw_citation_url(raw_id: &str) -> String {
    format!("memivy://raw/{raw_id}")
}

/// Extract lexical search terms from raw text for 0-token FTS5 pre-flight hints.
pub(crate) fn extract_preflight_terms(text: &str, max_terms: usize) -> Vec<String> {
    let mut terms = Vec::new();
    for token in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let chars: Vec<char> = token.chars().collect();
        if chars.iter().all(|c| c.is_ascii()) {
            if chars.len() >= 3 && token.len() <= 64 {
                terms.push(token.to_ascii_lowercase());
            }
        } else if chars.len() >= 2 && chars.len() <= 8 {
            terms.push(token.to_owned());
        } else if chars.len() > 8 {
            for win in chars.windows(3).step_by(2).take(4) {
                terms.push(win.iter().collect());
            }
        }
        if terms.len() >= max_terms * 3 {
            break;
        }
    }
    let mut seen = std::collections::HashSet::new();
    terms.retain(|t| seen.insert(t.clone()));
    terms.truncate(max_terms);
    terms
}
