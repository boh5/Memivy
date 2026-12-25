import { message } from "../i18n/messages";
import { useNotice } from "../i18n/react";
import { useTranslation } from "react-i18next";
import { unavailable } from "./api";
import { expireQueries, useResourceVersion } from "./resources";
import RecordNavigation from "./RecordNavigation";
import MarkdownEditor from "./MarkdownEditor";
import Markdown from "./Markdown";
import RelatedMemories from "./RelatedMemories";
import MemoryReceipts from "./MemoryReceipts";
import MemoryCollections from "./MemoryCollections";
import MemoryEvidence from "./MemoryEvidence";
import DraftConflict from "./DraftConflict";
import { notify } from "./Toast";
import { useEffect, useRef, useState } from "react";
import { Icon } from "../ui";
import {
  call,
  date,
  errorText,
  fullDate,
  keyOf,
  native,
  uid,
  type Detail,
  type ContextExportSelection,
  type Source,
  type SourceEvidence,
  type Key,
  type Receipt,
  type Version,
} from "./api";
import { Empty, ErrorNotice, Highlight, Modal, MoreMenu } from "./components";
import { useDraft } from "./useDraft";

function headToken(detail: Detail): string {
  return detail.content_sha256 || detail.current.id;
}

function Editor({
  detail,
  missingOnDisk = false,
  onSaved,
  onClose,
  onRefreshHead,
}: {
  detail: Detail;
  missingOnDisk?: boolean;
  onSaved: (r: Receipt) => void;
  onClose: () => void;
  onRefreshHead: () => Promise<void>;
}) {
  const { t } = useTranslation("workspace");
  const currentHead = headToken(detail);
  const draft = useDraft(keyOf(detail.key), {
    title: detail.title,
    body: detail.body,
    expected_version: currentHead,
  });
  const [busy, setBusy] = useState(false);
  const [error, setError] = useNotice();
  const [discard, setDiscard] = useState(false);
  const [latest, setLatest] = useState<Detail | null>(null);
  const lock = useRef(false);
  const conflict = !missingOnDisk && draft.ready && draft.value.expected_version !== currentHead;
  const externalConflict = conflict && !!detail.external_modified;

  async function save(overrideExpected?: string) {
    if (
      lock.current ||
      !draft.ready ||
      (!overrideExpected && conflict) ||
      draft.conflicted ||
      !draft.value.body.trim() ||
      !draft.value.title.trim()
    ) {
      return;
    }
    lock.current = true;
    setBusy(true);
    setError("");
    try {
      if (overrideExpected) {
        draft.update({ expected_version: overrideExpected });
      }
      const value = await draft.flush();
      const expectedVersion = missingOnDisk
        ? null
        : overrideExpected !== undefined
          ? overrideExpected
          : value.expected_version;
      const r = await call<Receipt>("library_edit", {
        draft: { ...value, expected_version: expectedVersion },
      });
      await draft.clear(value.request_id);
      setLatest(null);
      onSaved(r);
    } catch (e) {
      setError(errorText(e));
      if (e && typeof e === "object" && "code" in e && e.code === "conflict") await onRefreshHead();
    } finally {
      lock.current = false;
      setBusy(false);
    }
  }

  async function continueWithDraft() {
    if (lock.current || !latest || headToken(latest) !== currentHead || draft.conflicted) return;
    lock.current = true;
    setBusy(true);
    setError("");
    try {
      draft.update({ expected_version: headToken(latest) });
      await draft.flush();
      setLatest(null);
    } catch (e) {
      setError(errorText(e));
    } finally {
      lock.current = false;
      setBusy(false);
    }
  }

  async function adoptDiskVersion() {
    if (lock.current) return;
    lock.current = true;
    setBusy(true);
    setError("");
    try {
      await draft.clear();
      setLatest(null);
      onClose();
    } catch (e) {
      setError(errorText(e));
    } finally {
      lock.current = false;
      setBusy(false);
    }
  }

  return (
    <div className="memory-editor">
      <div className="section-heading">
        <h2>{t("detail.editCurrent")}</h2>
        <span>{!draft.ready ? t("detail.loadingDraft") : t("detail.draftSavedLocally")}</span>
      </div>
      <ErrorNotice text={draft.error || error} />
      <DraftConflict draft={draft} />
      {conflict && (
        <div className="workspace-warning" role="alert">
          {t(externalConflict ? "detail.externalConflict" : "detail.editConflict")}
          <button
            disabled={busy}
            onClick={() => {
              setError("");
              setLatest(detail);
            }}
          >
            {t(externalConflict ? "detail.externalCompare" : "detail.viewLatest")}
          </button>
        </div>
      )}
      <label>
        {t("detail.titleLabel")}
        <input
          aria-label={t("detail.titleAria")}
          value={draft.value.title}
          disabled={!draft.ready || busy}
          onChange={(e) => draft.update({ title: e.target.value })}
          onKeyDown={(e) => {
            if (
              (e.metaKey || e.ctrlKey) &&
              e.key.toLowerCase() === "s" &&
              !e.nativeEvent.isComposing &&
              e.keyCode !== 229
            ) {
              e.preventDefault();
              void save();
            }
          }}
        />
      </label>
      {draft.ready && (
        <MarkdownEditor
          label={t("detail.bodyLabel")}
          value={draft.value.body}
          disabled={busy}
          autoFocus
          onChange={(body) => draft.update({ body })}
          onSave={() => void save()}
        />
      )}
      <div className="action-row">
        <button
          className="send-button"
          title={t("detail.saveHelp")}
          aria-keyshortcuts="Meta+s"
          disabled={
            busy ||
            !draft.ready ||
            conflict ||
            draft.conflicted ||
            !draft.value.body.trim() ||
            !draft.value.title.trim()
          }
          onClick={() => void save()}
        >
          {busy
            ? t("detail.saving")
            : missingOnDisk
              ? t("detail.saveAgainAsFile")
              : t("detail.saveVersion")}
        </button>
        <button className="outline-button" disabled={busy} onClick={onClose}>
          {t("detail.continueLater")}
        </button>
        <button className="quiet" disabled={busy} onClick={() => setDiscard(true)}>
          {t("detail.discard")}
        </button>
      </div>
      {discard && (
        <Modal title={t("detail.discardTitle")} onClose={() => setDiscard(false)}>
          <p>{t("detail.discardBody")}</p>
          <div className="action-row">
            <button className="outline-button" onClick={() => setDiscard(false)}>
              {t("detail.continueEditing")}
            </button>
            <button
              className="send-button"
              onClick={() =>
                void draft
                  .clear()
                  .then(onClose)
                  .catch((e) => setError(errorText(e)))
              }
            >
              {t("detail.discardDraft")}
            </button>
          </div>
        </Modal>
      )}
      {latest && (
        <Modal
          title={t(externalConflict ? "detail.externalDiskTitle" : "detail.latestTitle")}
          onClose={() => {
            if (!busy) setLatest(null);
          }}
          className="edit-conflict-dialog"
        >
          <p>{t("detail.rebaseHelp")}</p>
          <div className="change-comparison">
            <section>
              <h3>{t(externalConflict ? "detail.externalDiskTitle" : "detail.latestTitle")}</h3>
              <strong>{latest.title}</strong>
              <Markdown text={latest.body} />
            </section>
            <section>
              <h3>{t("detail.yourDraft")}</h3>
              <strong>{draft.value.title}</strong>
              <Markdown text={draft.value.body} />
            </section>
          </div>
          <ErrorNotice text={draft.error || error} />
          <div className="action-row">
            <button
              className="outline-button"
              data-modal-autofocus
              disabled={busy}
              onClick={() => setLatest(null)}
            >
              {t("detail.cancel")}
            </button>
            {headToken(latest) !== currentHead ? (
              <button
                className="send-button"
                disabled={busy}
                onClick={() => setLatest(detail)}
              >
                {t("detail.viewLatest")}
              </button>
            ) : externalConflict ? (
              <>
                <button
                  className="outline-button"
                  disabled={busy}
                  onClick={() => void adoptDiskVersion()}
                >
                  {t("detail.useDiskVersion")}
                </button>
                <button
                  className="outline-button"
                  disabled={busy || draft.conflicted}
                  onClick={() => void continueWithDraft()}
                >
                  {t("detail.backToManualMerge")}
                </button>
                <button
                  className="send-button"
                  disabled={busy || draft.conflicted}
                  onClick={() => void save(headToken(latest))}
                >
                  {busy ? t("detail.saving") : t("detail.keepMyVersion")}
                </button>
              </>
            ) : (
              <button
                className="send-button"
                disabled={busy || draft.conflicted}
                onClick={() => void continueWithDraft()}
              >
                {busy ? t("detail.saving") : t("detail.rebaseDraft")}
              </button>
            )}
          </div>
        </Modal>
      )}
    </div>
  );
}

export default function MemoryDetail({
  record,
  revision: requestedRevision = 0,
  query,
  initialReceipt,
  onChanged,
  onDiscuss,
  onOpenDiscussion,
  onBack,
  collectionId,
  onCopyContext,
}: {
  onCopyContext?: (selection: ContextExportSelection) => void;
  collectionId?: string;
  record: Key;
  initialReceipt: Receipt | null;
  revision?: number;
  query: string;
  onChanged: (key?: Key, receipt?: Receipt) => void;
  onBack: () => void;
  onDiscuss: (detail: Detail, related?: Source[]) => Promise<void>;
  onOpenDiscussion: (id: string) => Promise<void>;
}) {
  const { t } = useTranslation("workspace");
  const [headRefresh, setHeadRefresh] = useState(0);
  const revision =
    useResourceVersion([
      { domain: "memory", entity: `${record.kind}:${record.id}` },
      { domain: "vault" },
    ]) +
    requestedRevision +
    headRefresh;
  const [detail, setDetail] = useState<Detail | null>(null);
  const [error, setError] = useNotice();
  const [loading, setLoading] = useState(true);
  const [missingOnDisk, setMissingOnDisk] = useState(false);
  const [editing, setEditing] = useState(false);
  const [version, setVersion] = useState<Version | null>(null);
  const [archive, setArchive] = useState<{ id: string; text: string } | null>(null);
  const [linkedRaw, setLinkedRaw] = useState<SourceEvidence | null>(null);
  const [confirmation, setConfirmation] = useState<
    "trash" | "purge" | "restore_version" | "restore_archive" | null
  >(null);
  const [busy, setBusy] = useState(false);
  const [receipt, setReceipt] = useState<Receipt | null>(
    initialReceipt?.action === "undo" ? null : initialReceipt,
  );
  const [, setNotice, noticeMessage] = useNotice(
    initialReceipt?.action === "undo"
      ? message("workspace", "detail.undoNotice")
      : initialReceipt
        ? message("workspace", "detail.savedNewVersion")
        : "",
  );
  useEffect(() => {
    if (noticeMessage) notify(noticeMessage);
  }, [noticeMessage, receipt?.request_id]);

  const loadedRecord = useRef<string | null>(null);
  const [pendingDetail, setPendingDetail] = useState<Detail | null>(null);
  const currentDetail = useRef(detail);
  currentDetail.current = detail;
  const hasUnsavedReview = useRef(false);
  hasUnsavedReview.current = editing;
  const actionId = useRef(uid());
  const undoId = useRef(uid());
  const actionLock = useRef(false);

  useEffect(() => {
    let alive = true;
    setLoading(loadedRecord.current !== keyOf(record));
    setError("");
    void call<Detail>("library_detail", { key: record, archives: false })
      .then((d) => {
        if (!alive) return;
        setMissingOnDisk(false);
        const previous = currentDetail.current;
        const backgroundHead =
          loadedRecord.current === keyOf(record) &&
          previous?.state === "active" &&
          d.state === "active" &&
          headToken(previous) !== headToken(d) &&
          !hasUnsavedReview.current &&
          !actionLock.current;
        loadedRecord.current = keyOf(record);
        if (backgroundHead) setPendingDetail(d);
        else {
          setDetail(d);
          setPendingDetail(null);
        }
      })
      .catch((e) => {
        if (!alive) return;
        if (unavailable(e) && hasUnsavedReview.current) {
          setMissingOnDisk(true);
        } else {
          setDetail((current) =>
            loadedRecord.current === keyOf(record) && !unavailable(e) ? current : null,
          );
          if (unavailable(e)) setPendingDetail(null);
        }
        setError(errorText(e));
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, [record.id, record.kind, revision]);

  async function action(
    kind: "trash" | "purge" | "restore" | "restore_version" | "restore_archive" | "undo",
  ) {
    if (!detail || actionLock.current) return;
    actionLock.current = true;
    setBusy(true);
    setError("");
    try {
      const payload =
        kind === "restore_archive"
          ? {
              action: "restore_archive",
              request_id: actionId.current,
              memory_id: record.id,
              expected: headToken(detail),
              capture_id: archive?.id,
            }
          : kind === "restore_version"
            ? {
                action: "restore_version",
                request_id: actionId.current,
                memory_id: record.id,
                expected: headToken(detail),
                version_id: version?.id,
              }
            : kind === "undo"
              ? {
                  action: "undo",
                  request_id: undoId.current,
                  original_request: receipt?.request_id,
                }
              : {
                  action: kind,
                  key: record,
                  ...(kind === "trash" ? { expected: headToken(detail) } : {}),
                };
      const result = await call<Receipt | { revision: number } | null>("library_action", {
        action: payload,
      });
      actionId.current = uid();
      undoId.current = uid();
      setConfirmation(null);
      if (kind === "trash" || kind === "purge" || kind === "restore") {
        if (kind === "trash" && result && "revision" in result) {
          const ver = headToken(detail);
          const { revision: rev } = result;
          notify(
            message("workspace", "detail.trashedNotice"),
            message("workspace", "collection.undo"),
            () => {
              notify(message("workspace", "detail.restoringNotice"));
              void call("library_action", {
                action: { action: "undo_trash", key: record, version: ver, revision: rev },
              })
                .then(() => notify(message("workspace", "detail.restoredNotice")))
                .catch((e) =>
                  notify(message("workspace", "detail.undoTrashFailed", { error: errorText(e) })),
                );
            },
            8000,
          );
        } else {
          notify(
            message(
              "workspace",
              kind === "restore"
                ? "detail.restoredNotice"
                : kind === "purge"
                  ? "detail.purgedNotice"
                  : "detail.trashedNotice",
            ),
          );
        }
        onChanged();
        onBack();
      } else {
        const r = result && "request_id" in result ? result : null;
        setReceipt(kind === "undo" ? null : r);
        setNotice(
          kind === "undo"
            ? message("workspace", "detail.undoNotice")
            : message("workspace", "detail.restoredVersion"),
        );
        setVersion(null);
        onChanged(record, r || undefined);
      }
    } catch (e) {
      setError(errorText(e));
    } finally {
      actionLock.current = false;
      setBusy(false);
    }
  }

  async function revealInFinder() {
    if (!detail || actionLock.current) return;
    actionLock.current = true;
    setBusy(true);
    setError("");
    try {
      await call("vault_reveal", { relPath: detail.rel_path ?? null });
    } catch (e) {
      setError(errorText(e));
    } finally {
      actionLock.current = false;
      setBusy(false);
    }
  }

  async function openVaultLink(target: { kind: "wiki" | "raw"; relPath: string }) {
    if (target.kind === "wiki") {
      try {
        const loaded = await call<Detail>("library_detail", {
          key: { kind: "wiki", id: target.relPath, rel_path: target.relPath },
          archives: false,
        });
        onChanged(loaded.key);
      } catch (e) {
        setError(errorText(e));
      }
      return;
    }
    const rawId = target.relPath.split("/").pop()?.replace(/\.md$/i, "") || target.relPath;
    try {
      const evidence = await call<SourceEvidence>("discussion_source", {
        source: { kind: "raw", id: rawId, rel_path: target.relPath },
      });
      setLinkedRaw(evidence);
    } catch (e) {
      setError(errorText(e));
    }
  }

  if (detail?.state === "merged") {
    return (
      <section className="memory-detail-pane" aria-label={t("detail.mergedAria")}>
        <div className="memory-detail-toolbar">
          <button className="detail-back" onClick={onBack}>
            <Icon name="chevron" size={15} />
            {t("detail.backToList")}
          </button>
          <span>{t("detail.mergedStatus")}</span>
        </div>
        <div className="memory-detail-scroll">
          <header className="memory-title-block">
            <h1>{detail.title}</h1>
            <p>{t("detail.mergedText")}</p>
          </header>
          <MemoryReceipts
            record={record}
            onOpen={(key) => onChanged(key)}
            onRefresh={() => onChanged(record)}
          />
          <ErrorNotice text={error} />
        </div>
      </section>
    );
  }

  const trashed = detail?.state === "trashed";
  const isRawRecord = record.kind === "raw";

  return (
    <section className="memory-detail-pane" aria-label={t("detail.memoryAria")}>
      <div className="memory-detail-toolbar">
        <button className="detail-back" onClick={onBack}>
          <Icon name="chevron" size={15} />
          {t("detail.backToList")}
        </button>
        {trashed && <span>{t("detail.trashStatus")}</span>}
        {pendingDetail && (
          <button
            className="quiet"
            onClick={() => {
              setDetail(pendingDetail);
              setPendingDetail(null);
            }}
          >
            {t(pendingDetail.external_modified ? "detail.externalUpdatedBanner" : "detail.newVersion")}
          </button>
        )}
        <div className="toolbar-actions">
          {detail &&
            (trashed ? (
              <>
                <button disabled={busy} onClick={() => void action("restore")}>
                  {t("detail.restoreMemory")}
                </button>
                <button
                  className="danger-text"
                  disabled={busy}
                  onClick={() => setConfirmation("purge")}
                >
                  {t("detail.deleteForever")}
                </button>
              </>
            ) : (
              <>
                {!isRawRecord && (
                  <>
                    <button
                      className="detail-edit-action"
                      aria-label={t("detail.edit")}
                      disabled={busy || loading || editing || !!detail.evicted_in_icloud}
                      onClick={() => {
                        if (pendingDetail) {
                          setDetail(pendingDetail);
                          setPendingDetail(null);
                        }
                        setEditing(true);
                      }}
                    >
                      <Icon name="pencil" size={15} />
                      {t("detail.edit")}
                    </button>
                    <button
                      className="detail-discuss-action"
                      disabled={busy || loading || editing}
                      onClick={() => {
                        setError("");
                        setBusy(true);
                        void onDiscuss(detail)
                          .catch((e) => setError(errorText(e)))
                          .finally(() => setBusy(false));
                      }}
                    >
                      <Icon name="chat" size={15} />
                      {t("detail.discuss")}
                    </button>
                    <span className="toolbar-divider" aria-hidden="true" />
                    <RecordNavigation record={record} onChanged={() => onChanged()} />
                  </>
                )}
                <MoreMenu>
                  {!isRawRecord && onCopyContext && (
                    <button
                      disabled={busy || loading || editing}
                      onClick={() =>
                        onCopyContext({
                          memory_id: detail.key.id,
                          version_id: headToken(detail),
                          title: detail.title,
                        })
                      }
                    >
                      {t("contextExport.title")}
                    </button>
                  )}
                  <button
                    disabled={busy || loading || !native}
                    onClick={() => void revealInFinder()}
                  >
                    {t("detail.revealInFinder")}
                  </button>
                  <button disabled={busy} onClick={() => setConfirmation("trash")}>
                    {t("detail.moveToTrash")}
                  </button>
                </MoreMenu>
              </>
            ))}
        </div>
      </div>
      <ErrorNotice text={error} />
      {!detail ? (
        <Empty
          title={loading ? t("detail.opening") : t("detail.unavailable")}
          text={loading ? t("detail.readLocal") : t("detail.unavailableText")}
        />
      ) : detail.evicted_in_icloud && !editing ? (
        <div className="memory-detail-scroll">
          <Empty title={t("detail.icloudDownloadingTitle")} text={t("detail.icloudDownloadingText")}>
            <button
              className="outline-button"
              onClick={() => {
                void expireQueries(["library_detail"]).then(() =>
                  setHeadRefresh((value) => value + 1),
                );
              }}
            >
              {t("detail.icloudRetry")}
            </button>
          </Empty>
        </div>
      ) : (
        <div className="memory-detail-scroll">
          <header className="memory-title-block">
            <h1>
              <Highlight text={detail.title} query={query} />
            </h1>
            <span className="eyebrow">
              <Icon name="leaf" size={14} />
              {t("detail.versionMeta", {
                actor:
                  detail.current.actor === "external"
                    ? t("detail.editedByExternal")
                    : detail.current.actor === "user"
                      ? detail.current.reason === "create"
                        ? t("detail.recordedByMe")
                        : t("detail.editedByMe")
                      : t("detail.aiOrganized"),
                date: date(detail.current.created_at),
              })}
            </span>
          </header>
          {!trashed && !isRawRecord && <MemoryCollections record={record} />}
          <div className="memory-reading-content">
            {editing && !trashed ? (
              <Editor
                detail={detail}
                missingOnDisk={missingOnDisk}
                onClose={() => {
                  setEditing(false);
                  setMissingOnDisk(false);
                }}
                onRefreshHead={async () => {
                  try {
                    await expireQueries(["library_detail"]);
                    setHeadRefresh((value) => value + 1);
                  } catch (e) {
                    setError(errorText(e));
                  }
                }}
                onSaved={(r) => {
                  setEditing(false);
                  setMissingOnDisk(false);
                  setReceipt(r);
                  undoId.current = uid();
                  setNotice(message("workspace", "detail.savedNewVersion"));
                  onChanged(record, r);
                }}
              />
            ) : (
              <div>
                <Markdown
                  text={detail.body}
                  query={query}
                  currentPath={detail.rel_path || "wiki/page.md"}
                  onNavigateLink={(target) => void openVaultLink(target)}
                />
              </div>
            )}
            {!editing && !isRawRecord && (
              <>
                {!trashed &&
                  receipt?.status === "applied" &&
                  (receipt.after_version === headToken(detail) ||
                    receipt.after_version === detail.current.id) && (
                    <div className="memory-change-receipt" role="status">
                      <Icon name="check" size={15} />
                      <span>{t("detail.savedNewVersion")}</span>
                      <button disabled={busy} onClick={() => void action("undo")}>
                        {t("detail.undoChange")}
                      </button>
                    </div>
                  )}
                {!trashed && (
                  <MemoryReceipts
                    presentation="summary"
                    currentVersion={headToken(detail)}
                    excludedReceipt={receipt?.request_id}
                    record={record}
                    onOpen={(key) => onChanged(key)}
                    onRefresh={() => onChanged(record)}
                  />
                )}
                <MemoryEvidence
                  detail={detail}
                  revision={revision}
                  query={query}
                  busy={busy}
                  onRefresh={onChanged}
                  onOpenDiscussion={onOpenDiscussion}
                  onRestoreArchive={(value) => {
                    setArchive(value);
                    actionId.current = uid();
                    setConfirmation("restore_archive");
                  }}
                  onRestoreVersion={(value) => {
                    setVersion(value);
                    actionId.current = uid();
                    setConfirmation("restore_version");
                  }}
                />
                {!trashed && (
                  <RelatedMemories
                    collectionId={collectionId}
                    paused={!!pendingDetail}
                    key={headToken(detail)}
                    memoryId={detail.key.id}
                    versionId={headToken(detail)}
                    onOpen={onChanged}
                    onDiscuss={(sources) => onDiscuss(detail, sources)}
                  />
                )}
              </>
            )}
          </div>
        </div>
      )}
      {linkedRaw && (
        <Modal title={t("discussion.sourceTitle")} onClose={() => setLinkedRaw(null)}>
          <h3>{linkedRaw.title}</h3>
          <p className="field-help">
            {t("discussion.sourceMeta", {
              label: t("discussion.originalCapture"),
              date: fullDate(linkedRaw.recorded_at),
            })}
          </p>
          <p className="readable-text">{linkedRaw.text}</p>
        </Modal>
      )}
      {confirmation && (
        <Modal
          title={
            confirmation === "trash"
              ? t("detail.trashTitle")
              : confirmation === "purge"
                ? t("detail.purgeTitle")
                : confirmation === "restore_archive"
                  ? t("detail.restoreArchiveTitle")
                  : t("detail.restoreVersionTitle")
          }
          onClose={() => {
            if (!busy) setConfirmation(null);
          }}
        >
          <p>
            {confirmation === "trash"
              ? t("detail.trashBody")
              : confirmation === "purge"
                ? t("detail.purgeBody", { product: "Memivy" })
                : t("detail.restoreBody")}
          </p>
          {confirmation === "restore_archive" && archive && (
            <div className="readable-text">{archive.text}</div>
          )}
          <ErrorNotice text={error} />
          <div className="action-row">
            <button
              className="outline-button"
              disabled={busy}
              data-modal-autofocus
              onClick={() => setConfirmation(null)}
            >
              {t("detail.cancel")}
            </button>
            <button
              className={confirmation === "purge" ? "send-button destructive" : "send-button"}
              disabled={busy}
              onClick={() => void action(confirmation)}
            >
              {busy
                ? t("detail.processing")
                : confirmation === "trash"
                  ? t("detail.moveToTrash")
                  : confirmation === "purge"
                    ? t("detail.deleteForever")
                    : t("detail.confirmRestore")}
            </button>
          </div>
        </Modal>
      )}
    </section>
  );
}
