import { resourceCall } from "./resources";
import { isTauri } from "@tauri-apps/api/core";
import i18n from "../i18n";
import { formatDate, formatFullDate } from "../i18n/format";
import { message, type UiMessage } from "../i18n/messages";
import errors from "../../locales/en/errors.json";

export const native = isTauri();
export type Source = { kind: "capture" | "version" | "wiki" | "raw"; id: string; rel_path?: string };
export type SourceEvidence = {
  source: Source;
  title: string;
  text: string;
  truncated: boolean;
  recorded_at: number;
  current: boolean;
  edited_since_cited?: boolean;
  start: number;
  additional_spans?: { start: number; text: string; truncated: boolean }[];
};
export type Key = { kind: "memory" | "wiki" | "raw"; id: string; rel_path?: string };
export type Origin = {
  kind: "user" | "voice" | "mcp" | "agent" | "conversation" | "discussion" | "imported";
  file_name?: string;
  app?: string;
  project?: string | null;
  uri?: string | null;
  conversation_id?: string;
  message_id?: string;
  message_role?: "user" | "assistant";
  confirmed_by?: string;
  authorship?: "user" | "imported_unknown" | "third_party";
};
export type Raw = {
  id: string;
  text: string;
  origin: Origin;
  created_at: number;
};
export type RawStatus = "pending" | "compiling" | "compiled" | "compile_failed" | "raw_only" | "undone";
export type RawItem = {
  id: string;
  rel_path: string;
  text: string;
  snippet: string;
  title?: string | null;
  context?: string | null;
  origin: Origin;
  created_at: number;
  status: RawStatus;
  error_code?: string | null;
  compiled_pages: { id: string; rel_path: string; title: string }[];
};
export type RawPage = {
  items: RawItem[];
  next_offset: number | null;
  pending_count: number;
};
export type RawCompileResult = {
  topic?: Topic | null;
  receipt?: Receipt | null;
  compiled_count: number;
  remaining_pending: number;
};
export type Row = {
  key: Key;
  title: string;
  snippet: string;
  updated_at: number;
  origin: Origin | null;
  rel_path?: string;
  record_kind?: "wiki" | "raw";
};
export type Page = { items: Row[]; next_offset: number | null; degraded_reason?: string | null };
export type Query = {
  query: string;
  trash: boolean;
  origin?: string;
  project?: string;
  since?: number;
  until?: number;
  offset?: number;
  limit?: number;
  pinned?: boolean;
  collection_id?: string;
  exclude_collection_id?: string;
  oldest?: boolean;
};
export type Version = {
  id: string;
  memory_id: string;
  parent_id: string | null;
  title: string;
  body: string;
  actor: "user" | "ai" | "external";
  reason: string;
  created_at: number;
  capture_ids: string[];
};
export type Detail = {
  key: Key;
  state: string;
  title: string;
  body: string;
  rel_path?: string;
  content_sha256?: string;
  evicted_in_icloud?: boolean;
  external_modified?: boolean;
  current: Version;
  history: Version[];
  history_count?: number;
  source_count?: number;
  sources: { id: string; capture: Raw | null; conversation_available: boolean | null }[];
};
export type VaultSyncKind = "none" | "icloud" | "cloud";
export type VaultInfo = {
  path: string;
  wiki_count: number;
  raw_count: number;
  pending_count: number;
  last_lint_at?: number | null;
  synced_folder_kind: VaultSyncKind;
  tcc_protected: boolean;
  legacy_db_status: "none" | "ready_to_migrate" | "migrated";
  legacy_counts?: { memories: number; captures: number } | null;
  obsolete_embedding_cache_bytes: number;
};
export type VaultMigrateResult = {
  migrated_wiki: number;
  migrated_raw: number;
  skipped: number;
  backup_path: string;
  freed_embedding_bytes: number;
};
export type PageMetaSnapshot = {
  title: string;
  collections: string[];
  pinned: boolean;
  summary: string;
};
export type ChangeEntry = {
  rel_path?: string;
  record_key?: Key | null;
  op?: "create" | "append" | "update" | "merge_archive" | "trash" | "restore" | "meta_only";
  title?: string;
  before_sha256?: string | null;
  after_sha256?: string | null;
  before_meta?: PageMetaSnapshot | null;
  after_meta?: PageMetaSnapshot | null;
  before_body?: string | null;
  after_body?: string | null;
  blob_pruned?: boolean;
  receipt?: Receipt;
  before?: Version | null;
  after?: Version | null;
};
export type UndoConflictReason =
  | "newer_edit"
  | "external_edit"
  | "draft_active"
  | "deleted"
  | "icloud_dataless"
  | "blob_pruned";
export type UndoConflict = {
  rel_path?: string;
  record_key?: Key | null;
  title: string;
  reason: UndoConflictReason;
};
export type LintFindingKind = "duplicate" | "contradiction" | "bloated" | "stale" | "uncompiled";
export type LintFinding = {
  id: string;
  kind: LintFindingKind;
  severity: "high" | "medium" | "low";
  title: string;
  explanation: string;
  affected_paths: string[];
  evidence_raw_ids: string[];
  resolution_mode: "proposed_ops" | "ask_user";
  destructive?: boolean;
  preview_changes: ChangeEntry[];
  status?: "pending" | "applied" | "dismissed";
};
export type LintApplyResult = {
  receipt: Receipt | null;
  conflicts: UndoConflict[];
};
export type ContextExportSelection = { memory_id: string; version_id: string; title: string };
export type ContextExportSnapshot = {
  items: {
    memory_id: string;
    version_id: string;
    title: string;
    body: string;
    created_at: number;
    sources: { capture_id: string; recorded_at: number; origin: Origin }[];
  }[];
};
export type ContextExportDraft = {
  snapshot: ContextExportSnapshot | null;
  mode: "full" | "summary";
  selections: ContextExportSelection[];
  collection_id?: string;
};
export type ConclusionDestination =
  | { kind: "new" }
  | { kind: "existing"; memory_id: string; expected_version: string };
export type Draft = {
  context_export?: ContextExportDraft;
  destination?: ConclusionDestination;
  key: string;
  request_id: string;
  title: string;
  body: string;
  expected_version: string | null;
  context?: Source[];
  origin?: Origin;
};
export type Receipt = {
  op_id?: string;
  batch_id?: string | null;
  turn_id?: string | null;
  summary?: string | null;
  reason?: string | null;
  status: "applied" | "needs_review" | "undone";
  request_id: string;
  capture_id: string | null;
  before_version: string | null;
  memory_id: string | null;
  after_version: string | null;
  action: string;
  raw_ids?: string[];
  touched_paths?: string[];
  created_at?: number;
};
export type ImportFile = { id: string; file_name: string; bytes: number; error: string | null };
export type PreparedImport = { id: string; files: ImportFile[] };
export type ImportResult = {
  request_id: string;
  items: { file_name: string; status: "imported" | "duplicate"; memory_id: string; version_id: string }[];
  receipt: Receipt | null;
};
export type MemoryReceipt = Receipt & { logical_input_id: string | null; record_after_version: string | null };
export type AgentChangeGroup = { input_id: string; receipts: Receipt[] };
export type AgentUndoResult = { receipt: Receipt | null; conflicts: (string | UndoConflict)[] };
export type Topic = { id: string; title: string; updated_at: number; collection_id?: string | null };
export type Collection = {
  id: string;
  name: string;
  description: string;
  revision: number;
  count: number;
  source?: "managed" | "folder";
};
export type RecordNavigation = { pinned: boolean; collections: string[] };
export type Message = {
  followups: string[];
  receipts: Receipt[];
  lint_findings?: LintFinding[];
  lint_has_more?: boolean;
  progress: string | null;
  seq: number;
  id: string;
  text: string;
  role: string;
  turn_id: string;
  status: string;
  error_code: string | null;
  citations: { source: Source; available: boolean }[];
};
export type Settings = { configured: boolean };
export const keyOf = (key: Key) => `${key.kind}:${key.id}`;
export const uid = () => crypto.randomUUID();
export const date = formatDate;
export const fullDate = formatFullDate;
export const sourceName = (o: Origin | null) =>
  o?.kind === "imported"
    ? i18n.t("sourceImported", { name: o.file_name || "" })
    : o?.kind === "voice"
      ? i18n.t("sourceVoice")
      : o?.kind === "mcp" || o?.kind === "agent"
        ? o.app || i18n.t("sourceAgent")
        : o?.kind === "discussion"
          ? i18n.t("sourceDiscussion")
          : o?.kind === "conversation"
            ? i18n.t("sourceConclusion")
            : o?.app || i18n.t("sourceCapture");
export function errorCode(error: unknown): string | null {
  const code = error && typeof error === "object" && "code" in error ? error.code : undefined;
  return typeof code === "string" ? code : null;
}
export function errorText(error: unknown): UiMessage {
  const code = errorCode(error);
  return message(
    "errors",
    code && Object.hasOwn(errors, code) ? (code as keyof typeof errors) : "operation_failed",
  );
}
export const unavailable = (error: unknown) =>
  !!error && typeof error === "object" && "code" in error && error.code === "unavailable";

const previewRawId = "2026-12-24-185110-k7m2p9";
const previewRaw: Raw = {
  id: previewRawId,
  text: "I decided to focus on capturing, finding, and reading notes on macOS first.\n\nIdeas should be easy to save, even before they are fully formed.",
  origin: { kind: "user", app: "Memivy", project: "Product ideas", authorship: "user" },
  created_at: 1788667200000,
};
const previewRow: Row = {
  key: { kind: "memory", id: "pg_00000000000000000000000002", rel_path: "wiki/focus-on-desktop-experience.md" },
  title: "Focus on the desktop experience",
  snippet: previewRaw.text,
  updated_at: previewRaw.created_at,
  origin: previewRaw.origin,
  rel_path: "wiki/focus-on-desktop-experience.md",
  record_kind: "wiki",
};
const previewVersion: Version = {
  id: "sha256-preview-v1",
  memory_id: previewRow.key.id,
  parent_id: null,
  title: previewRow.title,
  body: previewRaw.text,
  actor: "user",
  reason: "create",
  created_at: previewRaw.created_at,
  capture_ids: [previewRaw.id],
};
const previewRawItem: RawItem = {
  id: previewRawId,
  rel_path: `raw/2026-12/${previewRawId}.md`,
  text: previewRaw.text,
  snippet: previewRaw.text,
  origin: previewRaw.origin,
  created_at: previewRaw.created_at,
  status: "compiled",
  compiled_pages: [{ id: previewRow.key.id, rel_path: previewRow.rel_path!, title: previewRow.title }],
};
let previewContextDraft: Draft | null = null;

export async function call<T>(name: string, args?: Record<string, unknown>): Promise<T> {
  if (native) return resourceCall<T>(name, args);
  if (name === "draft_read" && args?.key === "context_export") return structuredClone(previewContextDraft) as T;
  if (name === "draft_write" && (args?.draft as Draft)?.key === "context_export") {
    if ((previewContextDraft?.request_id || null) !== args?.expectedRequest) return false as T;
    previewContextDraft = structuredClone(args?.draft as Draft);
    return true as T;
  }
  if (name === "draft_clear" && args?.key === "context_export") {
    if (previewContextDraft?.request_id !== args?.request) return false as T;
    previewContextDraft = null;
    return true as T;
  }
  if (name === "context_export_prepare") {
    const selections = args?.selections as ContextExportSelection[];
    if (selections.length !== 1 || selections[0].memory_id !== previewRow.key.id || selections[0].version_id !== previewVersion.id) {
      throw { code: "context_export_stale" };
    }
    return {
      items: [
        {
          memory_id: previewRow.key.id,
          version_id: previewVersion.id,
          title: previewVersion.title,
          body: previewVersion.body,
          created_at: previewVersion.created_at,
          sources: [{ capture_id: previewRaw.id, recorded_at: previewRaw.created_at, origin: previewRaw.origin }],
        },
      ],
    } satisfies ContextExportSnapshot as T;
  }
  if (name === "context_export_validate" || name === "context_export_cancel") return undefined as T;
  if (name === "vault_info") {
    return {
      path: "~/Memivy",
      wiki_count: 1,
      raw_count: 1,
      pending_count: 0,
      last_lint_at: null,
      synced_folder_kind: "none",
      tcc_protected: false,
      legacy_db_status: "none",
      legacy_counts: null,
      obsolete_embedding_cache_bytes: 0,
    } satisfies VaultInfo as T;
  }
  if (name === "raw_list") {
    const filter = String(args?.filter ?? "all");
    const items = filter === "all" || filter === "compiled" ? [previewRawItem] : [];
    return { items, next_offset: null, pending_count: 0 } satisfies RawPage as T;
  }
  if (name === "cli_detect") {
    return [
      {
        agent: "codex",
        name: "Codex CLI",
        executable: "codex",
        binary_path: "/Users/preview/.local/bin/codex",
        version: "0.172.0",
        login_command: "codex login",
        auth_status: "authenticated",
        models: [
          { id: "gpt-6-luna", label: "GPT-6-Luna", detail: "gpt-6-luna" },
          { id: "gpt-5.6-luna", label: "GPT-5.6-Luna", detail: "gpt-5.6-luna" },
        ],
      },
      {
        agent: "agy",
        name: "Antigravity CLI (agy)",
        executable: "agy",
        binary_path: "/Users/preview/.local/bin/agy",
        version: "1.6.4",
        login_command: "agy login",
        auth_status: "login_required",
        models: [],
      },
      {
        agent: "claude",
        name: "Claude Code",
        executable: "claude",
        binary_path: "/Users/preview/.local/bin/claude",
        version: "2.1.332",
        login_command: "claude",
        auth_status: "authenticated",
        models: [],
      },
      {
        agent: "gemini",
        name: "Gemini CLI",
        executable: "gemini",
        binary_path: null,
        version: null,
        login_command: "gemini",
        auth_status: "unknown",
        models: [],
      },
    ] as T;
  }
  if (name === "raw_compile_cancel") return undefined as T;
  if (name === "models_load") {
    return {
      revision: "preview",
      llm: null,
      voice: {
        provider: "openai_compatible",
        source: "local",
        base_url: "",
        has_key: false,
        model: "",
        disable_reasoning: false,
        max_output_tokens: null,
        output_token_parameter: "max_tokens",
      },
      auto_compile: true,
    } as T;
  }
  if (name === "voice_status") {
    return {
      source: "local",
      label: "voice_local",
      local_available: false,
      enabled: false,
      preload: false,
      shortcut: "Alt+KeyR",
      state: "unloaded",
      backend: null,
      error: null,
      available: false,
      downloaded: 0,
      bytes: 1019141728,
      cache: "",
      session: null,
    } as T;
  }
  if (name === "navigation_collections") return [] as T;
  if (name === "navigation_record") return { pinned: false, collections: [] } as T;
  if (name === "memory_receipts") return [] as T;
  if (name === "activity_summary") {
    const d = new Date(previewRaw.created_at);
    const key = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
    return { memory_count: 1, days: [{ date: key, count: 1 }] } as T;
  }
  if (name === "activity_records") {
    return {
      items:
        Number(args?.since) <= previewRaw.created_at && Number(args?.until) > previewRaw.created_at
          ? [{ ...previewRow, id: previewRawId }]
          : [],
      next_offset: null,
    } as T;
  }
  if (name === "library_query") {
    const q = args?.query as Query;
    return {
      items:
        q.pinned || q.collection_id || q.trash || (q.query && !previewRaw.text.includes(q.query))
          ? []
          : [previewRow],
      next_offset: null,
    } as T;
  }
  if (name === "library_detail") {
    return {
      key: previewRow.key,
      state: "active",
      title: previewRow.title,
      body: previewRaw.text,
      rel_path: previewRow.rel_path,
      content_sha256: previewVersion.id,
      evicted_in_icloud: false,
      external_modified: false,
      current: previewVersion,
      history: args?.archives === false ? [] : [previewVersion],
      history_count: 1,
      source_count: 1,
      sources:
        args?.archives === false
          ? []
          : [{ id: previewRaw.id, capture: previewRaw, conversation_available: null }],
    } satisfies Detail as T;
  }
  if (
    name === "memory_related" ||
    name === "library_agent_changes" ||
    name === "library_topics" ||
    name === "discussion_messages"
  ) {
    return [] as T;
  }
  if (name === "library_projects") return ["Product ideas"] as T;
  if (name === "draft_read") return null as T;
  if (name === "workspace_settings") return { configured: false } as T;
  throw { code: "native_required" };
}
