import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { useNotice } from "../i18n/react";
import {
  call,
  errorText,
  uid,
  type AgentChangeGroup,
  type AgentUndoResult,
  type ChangeEntry,
  type Key,
  type PageMetaSnapshot,
  type Receipt,
  type UndoConflict,
} from "./api";
import { ErrorNotice, Modal } from "./components";
import { useResourceVersion } from "./resources";
import Markdown from "./Markdown";

function renderMetaDelta(
  before: PageMetaSnapshot | null | undefined,
  after: PageMetaSnapshot | null | undefined,
  t: TFunction<"workspace">,
) {
  if (!before && !after) return null;
  const items: string[] = [];
  if (before && after && before.title !== after.title) {
    items.push(`${t("receipt.metaTitle")}: ${before.title} → ${after.title}`);
  }
  const beforeCols = new Set(before?.collections ?? []);
  const afterCols = new Set(after?.collections ?? []);
  const added = [...afterCols].filter((c) => !beforeCols.has(c));
  const removed = [...beforeCols].filter((c) => !afterCols.has(c));
  if (added.length) items.push(t("receipt.metaCollectionsAdded", { names: added.join(", ") }));
  if (removed.length) items.push(t("receipt.metaCollectionsRemoved", { names: removed.join(", ") }));
  if (before && after && before.pinned !== after.pinned) {
    items.push(t(after.pinned ? "receipt.metaPinned" : "receipt.metaUnpinned"));
  }
  if (before && after && before.summary !== after.summary) {
    items.push(t("receipt.metaSummary"));
  }
  if (!items.length) return null;
  return (
    <ul className="meta-delta-list">
      {items.map((line, i) => (
        <li key={i}>{line}</li>
      ))}
    </ul>
  );
}

export function renderChangeEntries(
  changes: ChangeEntry[],
  t: TFunction<"workspace">,
  onOpenRecord?: (key: Key) => void,
  plainBody = false,
) {
  return changes.map((change, index) => {
    const beforeBody = change.before_body !== undefined ? change.before_body : change.before?.body ?? null;
    const afterBody = change.after_body !== undefined ? change.after_body : change.after?.body ?? null;
    const recordKey: Key | null =
      change.record_key ??
      (change.after?.memory_id || change.before?.memory_id
        ? { kind: "memory", id: (change.after?.memory_id || change.before?.memory_id)! }
        : null);
    const title =
      change.title ||
      change.after_meta?.title ||
      change.before_meta?.title ||
      change.after?.title ||
      change.before?.title ||
      change.rel_path ||
      t("discussion.sourceDeleted");
    const hadPriorVersion = Boolean(change.before_sha256 || change.receipt?.before_version);
    return (
      <section
        key={`${change.rel_path ?? change.receipt?.request_id ?? index}:${index}`}
        className="discussion-change"
      >
        <button
          className="quiet"
          disabled={!recordKey || !onOpenRecord}
          onClick={() => {
            if (recordKey && onOpenRecord) onOpenRecord(recordKey);
          }}
        >
          {title}
        </button>
        {renderMetaDelta(change.before_meta, change.after_meta, t)}
        {change.blob_pruned ? (
          <p className="field-help">{t("receipt.blobPruned")}</p>
        ) : (
          (beforeBody !== null || afterBody !== null || change.op !== "meta_only") && (
            <div className="change-comparison">
              <section>
                <h3>{t("receipt.before")}</h3>
                {beforeBody !== null ? (
                  plainBody ? (
                    <p className="readable-text">{beforeBody}</p>
                  ) : (
                    <Markdown text={beforeBody} />
                  )
                ) : (
                  <p>{hadPriorVersion ? t("receipt.versionUnavailable") : t("receipt.newMemory")}</p>
                )}
              </section>
              <section>
                <h3>{t("receipt.after")}</h3>
                {afterBody !== null ? (
                  plainBody ? (
                    <p className="readable-text">{afterBody}</p>
                  ) : (
                    <Markdown text={afterBody} />
                  )
                ) : (
                  <p>{t("discussion.sourceDeleted")}</p>
                )}
              </section>
            </div>
          )
        )}
      </section>
    );
  });
}

export function ChangeComparisonList({
  changes,
  onOpenRecord,
}: {
  changes: ChangeEntry[];
  onOpenRecord?: (key: Key) => void;
}) {
  const { t } = useTranslation("workspace");
  return <>{renderChangeEntries(changes, t, onOpenRecord)}</>;
}

export function UndoConflicts({
  result,
  onOpenRecord,
}: {
  result: AgentUndoResult | { conflicts: (string | UndoConflict)[] } | null;
  onOpenRecord: (key: Key) => void;
}) {
  const { t } = useTranslation("workspace");
  if (!result || !result.conflicts.length) return null;
  return (
    <div className="workspace-error undo-conflicts" role="alert">
      <p>{t("input.undoConflict")}</p>
      <ul>
        {result.conflicts.map((entry, idx) => {
          if (typeof entry === "string") {
            return (
              <li key={entry}>
                <button className="quiet" onClick={() => onOpenRecord({ kind: "memory", id: entry })}>
                  {entry}
                </button>
              </li>
            );
          }
          const reasonKey = `receipt.conflict_${entry.reason}` as const;
          return (
            <li key={`${entry.rel_path ?? entry.title}:${idx}`}>
              {entry.record_key ? (
                <button className="quiet" onClick={() => onOpenRecord(entry.record_key!)}>
                  {entry.title}
                </button>
              ) : (
                <strong>{entry.title}</strong>
              )}
              <span className="undo-conflict-reason"> — {t(reasonKey)}</span>
            </li>
          );
        })}
      </ul>
    </div>
  );
}

export default function MemoryChanges({
  inputId,
  receipts,
  incomplete = false,
  onOpenRecord,
  onRefresh,
}: {
  inputId: string;
  receipts: Receipt[];
  incomplete?: boolean;
  onOpenRecord: (key: Key) => void;
  onRefresh: () => void;
}) {
  const { t } = useTranslation("workspace");
  const [changes, setChanges] = useState<ChangeEntry[] | null>(null);
  const [undo, setUndo] = useState<AgentUndoResult | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useNotice();
  const request = useRef(uid());
  const lock = useRef(false);
  const owner = useRef(inputId);
  const applied = receipts.filter((receipt) => receipt.status === "applied");
  const memoryCount = new Set(
    applied.flatMap((receipt) =>
      receipt.touched_paths?.length
        ? receipt.touched_paths
        : receipt.memory_id
          ? [receipt.memory_id]
          : [],
    ),
  ).size;

  useEffect(() => {
    owner.current = inputId;
    return () => {
      owner.current = "";
    };
  }, [inputId]);

  async function run(action: "changes" | "undo") {
    if (lock.current || owner.current !== inputId) return;
    lock.current = true;
    setBusy(true);
    setError("");
    setUndo(null);
    try {
      if (action === "changes") {
        const list = await call<ChangeEntry[]>("discussion_changes", { inputId });
        if (owner.current === inputId) setChanges(list);
      } else {
        const result = await call<AgentUndoResult>("discussion_undo", {
          inputId,
          requestId: request.current,
        });
        if (owner.current === inputId) {
          setUndo(result);
          onRefresh();
        }
      }
    } catch (e) {
      if (owner.current === inputId) setError(errorText(e));
    } finally {
      if (owner.current === inputId) {
        lock.current = false;
        setBusy(false);
      }
    }
  }

  if (!receipts.length) return null;
  return (
    <div className="discussion-receipt">
      <div className="mutation-receipt" role="status">
        {!!memoryCount && <span>{t("input.updatedMemories", { count: memoryCount })}</span>}
        {!applied.length && (
          <span>
            {t(
              receipts.every((receipt) => receipt.status === "undone")
                ? "input.changesUndone"
                : "receipt.notApplied",
            )}
          </span>
        )}
        <button disabled={busy} onClick={() => void run("changes")}>
          {t("receipt.viewChanges")}
        </button>
        {!!applied.length && (
          <button disabled={busy} onClick={() => void run("undo")}>
            {t("input.undoTurn")}
          </button>
        )}
      </div>
      {incomplete && !!applied.length && (
        <p className="field-help receipt-partial">{t("receipt.partial")}</p>
      )}
      <UndoConflicts result={undo} onOpenRecord={onOpenRecord} />
      <ErrorNotice text={error} />
      {changes && (
        <Modal title={t("receipt.changeTitle")} onClose={() => setChanges(null)}>
          {receipts.every((receipt) => receipt.status === "undone") && (
            <p className="field-help" role="status">
              {t("receipt.undoneHelp")}
            </p>
          )}
          {renderChangeEntries(changes, t, onOpenRecord)}
        </Modal>
      )}
    </div>
  );
}

export function MemoryChangeHistory({
  memoryId,
  onOpenRecord,
  onRefresh,
}: {
  memoryId: string;
  onOpenRecord: (key: Key) => void;
  onRefresh: () => void;
}) {
  const { t } = useTranslation("workspace");
  const revision = useResourceVersion([
    { domain: "memory", entity: `memory:${memoryId}` },
    { domain: "collection" },
  ]);
  const [groups, setGroups] = useState<AgentChangeGroup[]>([]);
  const [refresh, setRefresh] = useState(0);
  const [error, setError] = useNotice();
  useEffect(() => {
    let active = true;
    void call<AgentChangeGroup[]>("library_agent_changes", { memoryId })
      .then((value) => {
        if (active) setGroups(value);
      })
      .catch((e) => {
        if (active) setError(errorText(e));
      });
    return () => {
      active = false;
    };
  }, [memoryId, revision, refresh]);
  if (!groups.length && !error) return null;
  return (
    <section className="memory-change-history">
      <h3>{t("input.memoryChanges")}</h3>
      {groups.map((group) => (
        <MemoryChanges
          key={group.input_id}
          inputId={group.input_id}
          receipts={group.receipts}
          onOpenRecord={onOpenRecord}
          onRefresh={() => {
            setRefresh((value) => value + 1);
            onRefresh();
          }}
        />
      ))}
      <ErrorNotice text={error} />
    </section>
  );
}
