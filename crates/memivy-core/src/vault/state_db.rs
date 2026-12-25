//! Durable machine-local SQLite WAL database (`<app_dir>/vaults/<vault_id>/state.db`).
//! Stores conversations, drafts, agent execution logs, compile error markers, and the
//! 2PC operation/receipt history ledger (`ops`, `op_changes`, `pending_ops`).
//! Strictly separate from the disposable `cache.db` so cache rebuilds never lose state.
use super::types::*;
use crate::fs_util::ensure_private_dir;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const STATE_APPLICATION_ID: i64 = 0x4d565354; // MVST
pub const STATE_SCHEMA_VERSION: i64 = 1;

const STATE_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS vault_meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS ops (
    op_id TEXT PRIMARY KEY NOT NULL,
    request_id TEXT NOT NULL UNIQUE,
    fingerprint BLOB NOT NULL,
    batch_id TEXT,
    turn_id TEXT,
    actor TEXT NOT NULL CHECK(actor IN ('user','ai','mcp','external')),
    action TEXT NOT NULL CHECK(action IN ('capture','ingest','discussion','lint','edit','import','trash','restore','undo')),
    status TEXT NOT NULL CHECK(status IN ('applied','undone')),
    summary TEXT NOT NULL,
    raw_ids_json TEXT NOT NULL,
    touched_paths_json TEXT NOT NULL,
    trash_artifacts_json TEXT NOT NULL DEFAULT '[]',
    created_at INTEGER NOT NULL,
    undone_by_op_id TEXT
) STRICT;

CREATE TABLE IF NOT EXISTS op_changes (
    op_id TEXT NOT NULL REFERENCES ops(op_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    rel_path TEXT NOT NULL,
    record_kind TEXT CHECK(record_kind IS NULL OR record_kind IN ('wiki','raw')),
    record_id TEXT,
    op_kind TEXT NOT NULL CHECK(op_kind IN ('create','append','update','merge_archive','trash','restore','meta_only')),
    before_exists INTEGER NOT NULL CHECK(before_exists IN (0,1)),
    before_sha256 TEXT,
    after_exists INTEGER NOT NULL CHECK(after_exists IN (0,1)),
    after_sha256 TEXT,
    before_meta_json TEXT,
    after_meta_json TEXT,
    blob_pruned INTEGER NOT NULL DEFAULT 0 CHECK(blob_pruned IN (0,1)),
    PRIMARY KEY(op_id, seq)
) STRICT;

CREATE INDEX IF NOT EXISTS op_changes_by_path ON op_changes(rel_path, op_id);
CREATE INDEX IF NOT EXISTS ops_by_created ON ops(created_at DESC, op_id);
CREATE INDEX IF NOT EXISTS ops_by_turn ON ops(turn_id, created_at);
CREATE INDEX IF NOT EXISTS ops_by_batch ON ops(batch_id, created_at);

CREATE TABLE IF NOT EXISTS pending_ops (
    op_id TEXT PRIMARY KEY NOT NULL,
    payload_json TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS raw_compile_errors (
    raw_id TEXT PRIMARY KEY NOT NULL,
    raw_path TEXT NOT NULL,
    error_code TEXT NOT NULL,
    last_attempt_at INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS conversations (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL,
    collection_id TEXT,
    draft TEXT NOT NULL DEFAULT '',
    summary TEXT NOT NULL DEFAULT '',
    summary_through_seq INTEGER NOT NULL DEFAULT 0,
    title_generated INTEGER NOT NULL DEFAULT 0 CHECK(title_generated IN (0,1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS turns (
    id TEXT PRIMARY KEY NOT NULL,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    fingerprint BLOB NOT NULL,
    active_attempt TEXT,
    protocol_messages TEXT NOT NULL DEFAULT '[]',
    focused_paths TEXT NOT NULL DEFAULT '[]',
    input_origin TEXT,
    follow_ups TEXT NOT NULL DEFAULT '[]',
    progress TEXT,
    lint_findings_json TEXT,
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT NOT NULL UNIQUE,
    turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    role TEXT NOT NULL CHECK(role IN ('user','assistant')),
    text TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('processing','complete','failed','cancelled','interrupted')),
    error_code TEXT,
    created_at INTEGER NOT NULL,
    UNIQUE(turn_id, role),
    CHECK(role='assistant' OR status='complete')
) STRICT;

CREATE INDEX IF NOT EXISTS messages_by_conv ON messages(conversation_id, seq);

CREATE TABLE IF NOT EXISTS message_citations (
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('wiki','raw')),
    target_id TEXT NOT NULL,
    cited_sha256 TEXT,
    cited_rel_path TEXT,
    PRIMARY KEY(message_id, kind, target_id)
) STRICT;

CREATE TABLE IF NOT EXISTS workspace_drafts (
    key TEXT PRIMARY KEY NOT NULL,
    payload TEXT NOT NULL,
    updated_at INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS agent_operations (
    operation_id TEXT PRIMARY KEY NOT NULL,
    turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
    call_id TEXT NOT NULL,
    name TEXT NOT NULL,
    arguments TEXT NOT NULL,
    result TEXT,
    op_id TEXT,
    created_at INTEGER NOT NULL,
    UNIQUE(turn_id, call_id)
) STRICT;
"#;

pub fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(0)
}

/// Handle to `<app_dir>/vaults/<vault_id>/state.db`.
#[derive(Clone, Debug)]
pub struct StateDb {
    path: PathBuf,
}

impl StateDb {
    pub fn open(vault_local_dir: &Path) -> Result<Self> {
        ensure_private_dir(vault_local_dir)?;
        let path = vault_local_dir.join("state.db");
        if let Ok(meta) = fs::symlink_metadata(&path)
            && !meta.is_file()
        {
            return Err(VaultError::Invalid);
        }
        if !path.exists() {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let mut db = open_connection(&path)?;
        let tables: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )?;
        let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let ver: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if app == 0 && ver == 0 && tables == 0 {
            db.pragma_update(None, "journal_mode", "WAL")?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let recheck: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            if recheck == 0 {
                tx.execute_batch(STATE_SCHEMA_SQL)?;
                tx.pragma_update(None, "application_id", STATE_APPLICATION_ID)?;
                tx.pragma_update(None, "user_version", STATE_SCHEMA_VERSION)?;
            }
            tx.commit()?;
        } else if app != STATE_APPLICATION_ID || ver != STATE_SCHEMA_VERSION {
            return Err(VaultError::Schema);
        }
        Ok(Self { path })
    }

    /// Read `last_canonical_path` from an existing `state.db` without creating anything.
    pub fn read_last_canonical_path_readonly(vault_local_dir: &Path) -> Option<PathBuf> {
        let path = vault_local_dir.join("state.db");
        if !path.is_file() {
            return None;
        }
        let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        let val: String = db
            .query_row(
                "SELECT value FROM vault_meta WHERE key='last_canonical_path'",
                [],
                |r| r.get(0),
            )
            .ok()?;
        Some(PathBuf::from(val))
    }

    pub fn connect(&self) -> Result<Connection> {
        let db = open_connection(&self.path)?;
        let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let ver: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if app != STATE_APPLICATION_ID || ver != STATE_SCHEMA_VERSION {
            return Err(VaultError::Schema);
        }
        Ok(db)
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let db = self.connect()?;
        Ok(db
            .query_row("SELECT value FROM vault_meta WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let db = self.connect()?;
        db.execute(
            "INSERT INTO vault_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn auto_compile(&self) -> Result<bool> {
        Ok(self
            .get_meta("auto_compile")?
            .map(|v| v != "false" && v != "0")
            .unwrap_or(true))
    }

    pub fn set_auto_compile(&self, enabled: bool) -> Result<()> {
        self.set_meta("auto_compile", if enabled { "true" } else { "false" })
    }

    pub fn last_lint_at(&self) -> Result<Option<i64>> {
        Ok(self
            .get_meta("last_lint_at")?
            .and_then(|v| v.parse::<i64>().ok()))
    }

    pub fn set_last_lint_at(&self, ts_ms: i64) -> Result<()> {
        self.set_meta("last_lint_at", &ts_ms.to_string())
    }

    // --- Raw compile errors ---

    pub fn record_compile_error(
        &self,
        raw_id: &str,
        raw_path: &str,
        error_code: &str,
    ) -> Result<()> {
        let db = self.connect()?;
        db.execute(
            "INSERT INTO raw_compile_errors(raw_id, raw_path, error_code, last_attempt_at)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(raw_id) DO UPDATE SET raw_path=excluded.raw_path, error_code=excluded.error_code, last_attempt_at=excluded.last_attempt_at",
            params![raw_id, raw_path, error_code, now_ms()],
        )?;
        Ok(())
    }

    pub fn clear_compile_error(&self, raw_id: &str) -> Result<()> {
        let db = self.connect()?;
        db.execute("DELETE FROM raw_compile_errors WHERE raw_id=?1", [raw_id])?;
        Ok(())
    }

    pub fn all_compile_errors(&self) -> Result<HashMap<String, String>> {
        let db = self.connect()?;
        let mut stmt = db.prepare("SELECT raw_id, error_code FROM raw_compile_errors")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok(rows)
    }

    // --- Drafts ---

    pub fn save_draft(&self, key: &str, payload: &str) -> Result<()> {
        if key.trim().is_empty() || key.len() > 512 || payload.len() > 256 * 1024 {
            return Err(VaultError::Invalid);
        }
        let db = self.connect()?;
        db.execute(
            "INSERT INTO workspace_drafts(key, payload, updated_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET payload=excluded.payload, updated_at=excluded.updated_at",
            params![key, payload, now_ms()],
        )?;
        Ok(())
    }

    pub fn read_draft(&self, key: &str) -> Result<Option<StoredDraft>> {
        let db = self.connect()?;
        Ok(db
            .query_row(
                "SELECT key, payload, updated_at FROM workspace_drafts WHERE key=?1",
                [key],
                |r| {
                    Ok(StoredDraft {
                        key: r.get(0)?,
                        payload: r.get(1)?,
                        updated_at: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn clear_draft(&self, key: &str) -> Result<()> {
        let db = self.connect()?;
        db.execute("DELETE FROM workspace_drafts WHERE key=?1", [key])?;
        Ok(())
    }

    /// Check whether an active unsaved draft conflicts with `rel_path` or `page_id`
    /// (excluding `allow_draft_key` when the editor itself is committing its own draft).
    pub fn has_conflicting_draft(
        &self,
        rel_path: &str,
        page_id: Option<&str>,
        allow_draft_key: Option<&str>,
    ) -> Result<bool> {
        let db = self.connect()?;
        let mut stmt = db.prepare("SELECT key, payload FROM workspace_drafts")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (key, payload) = row?;
            if allow_draft_key == Some(key.as_str()) {
                continue;
            }
            if key == format!("wiki:{rel_path}")
                || page_id.is_some_and(|pid| {
                    key == format!("wiki:{pid}") || key == format!("memory:{pid}")
                })
            {
                return Ok(true);
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&payload)
                && (val.get("rel_path").and_then(|v| v.as_str()) == Some(rel_path)
                    || page_id.is_some_and(|pid| {
                        val.get("page_id").and_then(|v| v.as_str()) == Some(pid)
                    }))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // --- Conversations ---

    pub fn create_conversation(
        &self,
        id: &str,
        title: &str,
        collection_id: Option<&str>,
    ) -> Result<VaultConversation> {
        let ts = now_ms();
        let db = self.connect()?;
        db.execute(
            "INSERT INTO conversations(id, title, collection_id, draft, summary, summary_through_seq, title_generated, created_at, updated_at)
             VALUES(?1, ?2, ?3, '', '', 0, 0, ?4, ?4)",
            params![id, title, collection_id, ts],
        )?;
        Ok(VaultConversation {
            id: id.to_owned(),
            title: title.to_owned(),
            collection_id: collection_id.map(str::to_owned),
            draft: String::new(),
            summary: String::new(),
            summary_through_seq: 0,
            title_generated: false,
            created_at: ts,
            updated_at: ts,
        })
    }

    pub fn list_conversations(&self, limit: usize) -> Result<Vec<VaultConversation>> {
        let db = self.connect()?;
        let mut stmt = db.prepare(
            "SELECT id, title, collection_id, draft, summary, summary_through_seq, title_generated, created_at, updated_at
             FROM conversations ORDER BY updated_at DESC, id LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit.clamp(1, 500) as i64], |r| {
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
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn conversation_messages(&self, conversation_id: &str) -> Result<Vec<VaultMessage>> {
        let db = self.connect()?;
        let mut stmt = db.prepare(
            "SELECT seq, id, turn_id, conversation_id, role, text, status, error_code, created_at
             FROM messages WHERE conversation_id=?1 ORDER BY seq ASC",
        )?;
        let mut msgs = stmt
            .query_map([conversation_id], |r| {
                Ok(VaultMessage {
                    seq: r.get(0)?,
                    id: r.get(1)?,
                    turn_id: r.get(2)?,
                    conversation_id: r.get(3)?,
                    role: r.get(4)?,
                    text: r.get(5)?,
                    status: r.get(6)?,
                    error_code: r.get(7)?,
                    created_at: r.get(8)?,
                    citations: Vec::new(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut cit_stmt = db.prepare(
            "SELECT kind, target_id, cited_sha256, cited_rel_path FROM message_citations WHERE message_id=?1 ORDER BY kind, target_id",
        )?;
        for msg in &mut msgs {
            let citations = cit_stmt
                .query_map([&msg.id], |r| {
                    let kind_str: String = r.get(0)?;
                    let kind = if kind_str == "raw" {
                        RecordKind::Raw
                    } else {
                        RecordKind::Wiki
                    };
                    Ok(VaultMessageCitation {
                        kind,
                        target_id: r.get(1)?,
                        cited_sha256: r.get(2)?,
                        cited_rel_path: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            msg.citations = citations;
        }
        Ok(msgs)
    }

    // --- Op queries ---

    pub fn read_op_receipt(&self, op_id: &str) -> Result<Option<OpReceipt>> {
        let db = self.connect()?;
        db.query_row(
            "SELECT op_id, request_id, batch_id, turn_id, actor, action, status, summary, raw_ids_json, touched_paths_json, created_at
             FROM ops WHERE op_id=?1",
            [op_id],
            row_to_op_receipt,
        )
        .optional()
        .map_err(VaultError::from)
    }

    pub fn read_op_by_request_id(&self, request_id: &str) -> Result<Option<(OpReceipt, Vec<u8>)>> {
        let db = self.connect()?;
        db.query_row(
            "SELECT op_id, request_id, batch_id, turn_id, actor, action, status, summary, raw_ids_json, touched_paths_json, created_at, fingerprint
             FROM ops WHERE request_id=?1",
            [request_id],
            |r| Ok((row_to_op_receipt(r)?, r.get::<_, Vec<u8>>(11)?)),
        )
        .optional()
        .map_err(VaultError::from)
    }

    pub fn read_op_trash_artifacts(&self, op_id: &str) -> Result<Vec<String>> {
        let db = self.connect()?;
        let json_opt: Option<String> = db
            .query_row(
                "SELECT trash_artifacts_json FROM ops WHERE op_id=?1",
                [op_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json_opt
            .as_deref()
            .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
            .unwrap_or_default())
    }

    pub fn ops_for_page(&self, rel_path: &str, limit: usize) -> Result<Vec<OpReceipt>> {
        let db = self.connect()?;
        let mut stmt = db.prepare(
            "SELECT DISTINCT o.op_id, o.request_id, o.batch_id, o.turn_id, o.actor, o.action, o.status, o.summary, o.raw_ids_json, o.touched_paths_json, o.created_at
             FROM ops o JOIN op_changes c ON c.op_id = o.op_id
             WHERE c.rel_path = ?1
             ORDER BY o.created_at DESC, o.op_id DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(
                params![rel_path, limit.clamp(1, 200) as i64],
                row_to_op_receipt,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn ops_for_turn(&self, turn_id: &str) -> Result<Vec<OpReceipt>> {
        let db = self.connect()?;
        let mut stmt = db.prepare(
            "SELECT op_id, request_id, batch_id, turn_id, actor, action, status, summary, raw_ids_json, touched_paths_json, created_at
             FROM ops WHERE turn_id = ?1 AND action != 'undo' ORDER BY created_at ASC, op_id ASC",
        )?;
        let rows = stmt
            .query_map([turn_id], row_to_op_receipt)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Check whether a disk SHA-256 on `rel_path` was produced by a newer non-external Memivy op.
    pub fn is_known_internal_after_hash(
        &self,
        rel_path: &str,
        disk_sha256: &str,
        after_created_at: i64,
    ) -> Result<bool> {
        let db = self.connect()?;
        let found: bool = db.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM op_changes c JOIN ops o ON o.op_id = c.op_id
                WHERE c.rel_path = ?1 AND c.after_sha256 = ?2
                  AND o.actor != 'external' AND o.created_at >= ?3
             )",
            params![rel_path, disk_sha256, after_created_at],
            |r| r.get(0),
        )?;
        Ok(found)
    }
}

pub(crate) fn row_to_op_receipt(r: &rusqlite::Row<'_>) -> rusqlite::Result<OpReceipt> {
    let actor_s: String = r.get(4)?;
    let action_s: String = r.get(5)?;
    let status_s: String = r.get(6)?;
    let raw_ids_json: String = r.get(8)?;
    let touched_json: String = r.get(9)?;
    Ok(OpReceipt {
        op_id: r.get(0)?,
        request_id: r.get(1)?,
        batch_id: r.get(2)?,
        turn_id: r.get(3)?,
        actor: OpActor::parse(&actor_s).unwrap_or(OpActor::User),
        action: OpAction::parse(&action_s).unwrap_or(OpAction::Edit),
        status: OpStatus::parse(&status_s).unwrap_or(OpStatus::Applied),
        summary: r.get(7)?,
        raw_ids: serde_json::from_str(&raw_ids_json).unwrap_or_default(),
        touched_paths: serde_json::from_str(&touched_json).unwrap_or_default(),
        created_at: r.get(10)?,
    })
}

fn open_connection(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(750))?;
    db.pragma_update(None, "foreign_keys", true)?;
    db.pragma_update(None, "synchronous", "FULL")?;
    db.pragma_update(None, "secure_delete", true)?;
    Ok(db)
}
