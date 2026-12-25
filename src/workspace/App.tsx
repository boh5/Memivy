import { message } from "../i18n/messages";
import { useNotice } from "../i18n/react";
import { useTranslation } from "react-i18next";
import { finishVoiceInputs } from "./useVoice";
import { expireQueries, useResourceBridge, useResourceVersion } from "./resources";
import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { Icon } from "../ui";
import {
  call,
  errorText,
  keyOf,
  native,
  uid,
  type ContextExportSelection,
  type Collection,
  type Page,
  type RawCompileResult,
  type Row,
  type Detail,
  type Key,
  type Receipt,
  type Settings,
  type Source,
  type Topic,
  type VaultInfo,
} from "./api";
import { Empty, ErrorNotice, Modal, MoreMenu } from "./components";
import { flushDrafts, refreshDrafts } from "./useDraft";
import { installClickRecovery } from "./clickRecovery";
import MemoryDetail from "./MemoryDetail";
import MemoryList from "./MemoryList";
import RawInbox, { type RawFilter } from "./RawInbox";
import LegacyUpgradeModal from "./LegacyUpgradeModal";
import ImportMemories from "./ImportMemories";
import type { ImportOrganization } from "./importMemoryBatch";
import ContextExport from "./ContextExport";
import Activity from "./Activity";
import PaneResizeHandle from "./PaneResizeHandle";
import WorkspaceQuery from "./WorkspaceQuery";
import WorkspaceSidebar, { type WorkspacePage } from "./WorkspaceSidebar";
import SettingsPanel from "./Settings";
import Discussion, { type DiscussionComposerControls } from "./Discussion";
import type { InputSubmission } from "./CaptureForm";
import CollectionEditor from "./CollectionEditor";
import CollectionPicker from "./CollectionPicker";
import LanguageRecovery from "./LanguageRecovery";
import UpdateNotice from "./UpdateNotice";
import Toast, { notify } from "./Toast";
import { useDesktop, useWindowLifecycle, type MainRoute } from "./desktopApi";
import "../base.css";
import "./workspace.css";
import "./desktop.css";
import "./navigation.css";
import "./topbar.css";
import "./memory-detail.css";

type Handoff = { generation: number; target: "query" | "topic" | "view" };

export default function App() {
  const { t } = useTranslation("workspace");
  const [importOpen, setImportOpen] = useState(false);
  const importDispatches = useRef(new Set<string>());
  const [contextExport, setContextExport] = useState<{
    collectionId?: string;
    selection?: ContextExportSelection;
  } | null>(null);
  const [collections, setCollections] = useState<Collection[]>([]);
  const [pins, setPins] = useState<Row[]>([]);
  const [vaultInfo, setVaultInfo] = useState<VaultInfo | null>(null);
  const [upgradeSkipped, setUpgradeSkipped] = useState(false);
  const [rawFilter, setRawFilter] = useState<RawFilter>("all");
  const [compilingPending, setCompilingPending] = useState(false);
  const [collectionId, setCollectionId] = useState<string | null>(null);
  const [collectionEditor, setCollectionEditor] = useState<Collection | "new" | null>(null);
  const [collectionPicker, setCollectionPicker] = useState<Collection | null>(null);
  const [archiveConfirm, setArchiveConfirm] = useState<Collection | null>(null);
  const [collectionBusy, setCollectionBusy] = useState(false);
  const collectionLock = useRef(false);
  const [page, setPage] = useState<WorkspacePage>("library");
  const [selected, setSelected] = useState<Key | null>(null);
  const [selectedQuery, setSelectedQuery] = useState("");
  const [topic, setTopic] = useState<Topic | null>(null);
  const [topics, setTopics] = useState<Topic[]>([]);
  const [discussionControls, setDiscussionControls] = useState<DiscussionComposerControls | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [configured, setConfigured] = useState(false);
  const [settingsInitialPage, setSettingsInitialPage] = useState<"general" | "ai" | "voice">("general");
  useEffect(() => {
    if (!settingsOpen) setSettingsInitialPage("general");
  }, [settingsOpen]);
  useEffect(() => {
    const open = () => {
      setSettingsInitialPage("voice");
      setSettingsOpen(true);
    };
    window.addEventListener("voice-settings-request", open);
    return () => window.removeEventListener("voice-settings-request", open);
  }, []);
  const [windowError, setWindowError] = useNotice();
  const navigationRevision = useResourceVersion([
    { domain: "memory" },
    { domain: "navigation" },
    { domain: "collection" },
    { domain: "vault" },
  ]);
  const vaultRevision = useResourceVersion([{ domain: "vault" }, { domain: "raw" }, { domain: "memory" }]);
  const topicsRevision = useResourceVersion([
    { domain: "discussion" },
    { domain: "collection" },
    { domain: "vault" },
  ]);
  const settingsRevision = useResourceVersion([{ domain: "settings" }]);
  useResourceBridge((error) => setWindowError(errorText(error)));
  const [recallQuick, setRecallQuick] = useState(false);
  const [recallFocus, setRecallFocus] = useState(0);
  const [recallOpen, setRecallOpen] = useState(false);
  const recallTrigger = useRef<HTMLButtonElement>(null);
  const closeRecall = useCallback(() => setRecallOpen(false), []);
  const openRecall = useCallback(() => {
    setRecallOpen(true);
    setRecallFocus((v) => v + 1);
  }, []);
  const [topicFocus, setTopicFocus] = useState(0);
  const [sidebarHidden, setSidebarHidden] = useState(false);

  const [pendingReceipt, setPendingReceipt] = useState<{ key: string; receipt: Receipt } | null>(null);
  const [handoff, setHandoff] = useState<Handoff | null>(null);
  const handoffRef = useRef<Handoff | null>(null);
  const [restoreId, setRestoreId] = useState<string | null>(null);
  const [restoreNotice, setRestoreNotice] = useNotice();
  const pageRef = useRef(page);
  pageRef.current = page;
  const recallRoute = useRef({ topicId: topic?.id, focus: recallFocus });
  recallRoute.current = { topicId: topic?.id, focus: recallFocus };
  const desktop = useDesktop();
  useWindowLifecycle(setWindowError);

  const refresh = useCallback((key?: Key, receipt?: Receipt) => {
    if (key) setSelected(key);
    if (key && receipt) setPendingReceipt(receipt.action === "undo" ? null : { key: keyOf(key), receipt });
  }, []);

  const handoffReady = useCallback(() => {
    const pending = handoffRef.current;
    if (!pending) return;
    handoffRef.current = null;
    setHandoff(null);
    void call("desktop_handoff_ready", { generation: pending.generation }).catch((e) =>
      setWindowError(errorText(e)),
    );
  }, []);

  useEffect(() => {
    const root = document.querySelector<HTMLElement>(".memory-app");
    if (native && root) return installClickRecovery(root);
  }, []);

  useEffect(() => {
    if (!native) return;
    void call<{
      message: string;
      message_code?: "restore_completed" | "restore_rolled_back" | "restore_failed_preserved" | null;
      error_code?: string | null;
      previous_backup: string | null;
    } | null>("backup_result")
      .then((result) => {
        if (!result) return;
        const notice = result.message_code
          ? message("errors", result.message_code, {
              error: result.error_code ? errorText({ code: result.error_code }) : "",
            })
          : result.message;
        setRestoreNotice(
          result.previous_backup
            ? message("workspace", "app.restoreBackupWithCopy", {
                message: notice,
                path: result.previous_backup,
              })
            : notice,
        );
      })
      .catch((e) => setRestoreNotice(errorText(e)));
    const off = listen("restore-cancelled", () =>
      setRestoreNotice(message("workspace", "app.restoreCancelled")),
    );
    return () => {
      void off.then((f) => f());
    };
  }, []);

  useEffect(() => {
    if (!restoreId) return;
    setRestoreId(null);
    setRestoreNotice(message("workspace", "app.restorePreparing"));
    void call("backup_restore", { id: restoreId }).catch((e) => setRestoreNotice(errorText(e)));
  }, [restoreId]);

  useEffect(() => {
    let alive = true;
    void call<VaultInfo>("vault_info")
      .then((info) => {
        if (alive) setVaultInfo(info);
      })
      .catch(() => {
        /* Vault info is optional in minimal test fixtures. */
      });
    return () => {
      alive = false;
    };
  }, [vaultRevision]);

  useEffect(() => {
    let alive = true;
    void call<Collection[]>("navigation_collections")
      .then((c) => {
        if (alive) setCollections(c);
      })
      .catch((e) => {
        if (alive) setWindowError(errorText(e));
      });
    void call<Page>("library_query", { query: { query: "", trash: false, pinned: true, limit: 100 } })
      .then((p) => {
        if (alive) setPins(p.items);
      })
      .catch((e) => {
        if (alive) setWindowError(errorText(e));
      });
    return () => {
      alive = false;
    };
  }, [navigationRevision]);

  useEffect(() => {
    let alive = true;
    void call<Topic[]>("library_topics")
      .then((list) => {
        if (!alive) return;
        setTopics(list);
        setTopic((current) => {
          const updated = list.find((item) => item.id === current?.id);
          return current && updated && current.title !== updated.title
            ? { ...current, title: updated.title }
            : current;
        });
      })
      .catch((e) => {
        if (alive) setWindowError(errorText(e));
      });
    return () => {
      alive = false;
    };
  }, [topicsRevision]);

  useEffect(() => {
    let alive = true;
    void call<Settings>("workspace_settings")
      .then((s) => {
        if (alive) setConfigured(s.configured);
      })
      .catch((e) => {
        if (alive) setWindowError(errorText(e));
      });
    return () => {
      alive = false;
    };
  }, [settingsRevision]);

  useEffect(() => {
    if (!native) return;
    const events = [
      listen("desktop-settings", () => setSettingsOpen(true)),
      listen("workspace-close-request", () => {
        if (document.querySelector("dialog[open]")) {
          setWindowError(message("workspace", "app.closeDialogBeforeWindow"));
          return;
        }
        void finishVoiceInputs()
          .then(() => flushDrafts())
          .then(() => call("workspace_close"))
          .catch((e) => setWindowError(errorText(e)));
      }),
      listen<MainRoute>("desktop-route", (e) => {
        void flushDrafts()
          .then(() => refreshDrafts())
          .then(() => {
            if (document.querySelector("dialog[open]")) throw { code: "main_dialog_active" };
            const r = e.payload;
            let target: Handoff["target"];
            if (r.settings) {
              setSettingsInitialPage("ai");
              setSettingsOpen(true);
              target = "view";
            } else if (r.record) {
              openRecord(r.record);
              target = "view";
            } else if (r.topic) {
              setRecallQuick(r.quick);
              setTopic(r.topic);
              setPage("topic");
              setTopicFocus((v) => v + 1);
              target = "topic";
            } else {
              if (pageRef.current === "trash") setSelected(null);
              setPage("library");
              setCollectionId(null);
              setRecallOpen(true);
              setRecallQuick(r.quick);
              setRecallFocus((v) => v + 1);
              target = "query";
            }
            const pending = { generation: r.generation, target };
            handoffRef.current = pending;
            setHandoff(pending);
            refresh();
          })
          .catch((error) => {
            setWindowError(errorText(error));
            void call("desktop_handoff_ready", { generation: e.payload.generation, failed: true });
          });
      }),
    ];
    return () => {
      events.forEach((x) => void x.then((stop) => stop()));
    };
  }, [refresh]);

  useEffect(() => {
    if (handoff?.target === "view") {
      const frame = requestAnimationFrame(handoffReady);
      return () => cancelAnimationFrame(frame);
    }
  }, [handoff, handoffReady]);

  const newDiscussion = useCallback(() => {
    void finishVoiceInputs()
      .then(() => flushDrafts())
      .then(async () => {
        const next = await call<Topic>("discussion_open", {
          id: uid(),
          title: t("input.newDiscussion"),
          context: [],
          collectionId: page === "collection" ? collectionId : null,
        });
        setRecallOpen(false);
        setRecallQuick(false);
        setTopic(next);
        setPage("topic");
        setTopicFocus((value) => value + 1);
      })
      .catch((e) => setWindowError(errorText(e)));
  }, [page, collectionId, t]);

  useEffect(() => {
    const keyboard = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229 || e.repeat || document.querySelector("dialog[open]")) return;
      if (!e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) return;
      if (e.key.toLowerCase() === "k") {
        e.preventDefault();
        openRecall();
      }
      if (e.key.toLowerCase() === "n") {
        e.preventDefault();
        newDiscussion();
      }
    };
    window.addEventListener("keydown", keyboard);
    return () => window.removeEventListener("keydown", keyboard);
  }, [newDiscussion, openRecall]);

  async function submit(input: InputSubmission) {
    if (currentDiscussionControls) {
      await currentDiscussionControls.submit(input);
      if (
        pageRef.current === "topic" &&
        recallRoute.current.topicId === currentDiscussionControls.topicId &&
        recallRoute.current.focus === recallFocus
      ) {
        setRecallOpen(false);
        setTopicFocus((value) => value + 1);
      }
      return;
    }
    const currentTopic = page === "topic" ? topic?.id : undefined;
    const next = await call<Topic>("discussion_submit", {
      ...input,
      topicId: currentTopic,
      collectionId: queryScope,
      quick: recallQuick,
    });
    if (recallQuick) await desktop.update({ topic_id: next.id });
    if (pageRef.current === "trash") setSelected(null);
    setRecallOpen(false);
    setTopic(next);
    setPage("topic");
    setTopicFocus((value) => value + 1);
    refresh();
  }

  async function discuss(detail: Detail, related: Source[] = []) {
    const source: Source = { kind: "version", id: detail.current.id };
    const next = await call<Topic>("discussion_open", {
      id: uid(),
      title: detail.title,
      context: [source, ...related],
      collectionId: page === "collection" ? collectionId : null,
    });
    setRecallQuick(false);
    setTopic(next);
    setPage("topic");
    setTopicFocus((v) => v + 1);
    refresh();
  }

  async function startCheckup(scopeCollectionId?: string) {
    if (!configured) {
      setSettingsInitialPage("ai");
      setSettingsOpen(true);
      return;
    }
    setWindowError("");
    try {
      await finishVoiceInputs();
      await flushDrafts();
      const next = await call<Topic>("lint_start", {
        collectionId: scopeCollectionId ?? null,
        scope: scopeCollectionId ? "collection" : "all",
      });
      setRecallOpen(false);
      setRecallQuick(false);
      setTopic(next);
      setPage("topic");
      setTopicFocus((value) => value + 1);
      refresh();
    } catch (e) {
      setWindowError(errorText(e));
    }
  }

  async function compilePendingFromList() {
    if (!configured) {
      setSettingsInitialPage("ai");
      setSettingsOpen(true);
      return;
    }
    if (compilingPending) return;
    setCompilingPending(true);
    setWindowError("");
    try {
      const result = await call<RawCompileResult>("raw_compile", { rawIds: null });
      await expireQueries(["vault_info", "raw_list", "library_query"]);
      const updated = await call<VaultInfo>("vault_info").catch(() => null);
      if (updated) setVaultInfo(updated);
      if (result.topic) {
        setTopic(result.topic);
        setPage("topic");
        setTopicFocus((v) => v + 1);
      } else if (result.compiled_count > 0) {
        notify(message("workspace", "originals.compiledNotice", { count: result.compiled_count }));
      }
      refresh();
    } catch (e) {
      setWindowError(errorText(e));
    } finally {
      setCompilingPending(false);
    }
  }

  async function organizeImport(request: ImportOrganization) {
    await finishVoiceInputs();
    await flushDrafts();
    if (!importDispatches.current.has(request.id)) {
      await expireQueries(["library_detail"]);
      await Promise.all(
        request.memories.map(async (memory) => {
          const current = await call<Detail>("library_detail", {
            key: { kind: "memory", id: memory.memory_id },
            archives: false,
          });
          if (current.state !== "active" || current.current.id !== memory.version_id) {
            throw { code: "import_selection_changed" };
          }
        }),
      );
    }
    await call<Topic>("discussion_open", {
      id: request.topicId,
      title: request.title,
      context: request.context,
      collectionId: null,
    });
    importDispatches.current.add(request.id);
    const next = await call<Topic>("discussion_submit", {
      id: request.id,
      topicId: request.topicId,
      text: request.text,
      context: request.context,
      origin: { kind: "user", app: "Memivy", project: null, uri: null },
      collectionId: null,
      quick: false,
    });
    setImportOpen(false);
    setRecallOpen(false);
    setRecallQuick(false);
    setTopic(next);
    setPage("topic");
    setTopicFocus((value) => value + 1);
    refresh();
  }

  async function openImportDiscussion(id: string) {
    await finishVoiceInputs();
    await flushDrafts();
    const next = await call<Topic>("discussion_topic", { id });
    setImportOpen(false);
    setRecallOpen(false);
    setRecallQuick(false);
    setTopic(next);
    setPage("topic");
    setTopicFocus((value) => value + 1);
  }

  function openRecord(key: Key) {
    setRecallQuick(false);
    setSelected(key);
    setSelectedQuery("");
    setPage("library");
    setCollectionId(null);
  }
  function showLibrary() {
    setRecallQuick(false);
    if (page === "trash") setSelected(null);
    setPage("library");
    setCollectionId(null);
  }
  function showOriginals(filter: RawFilter = "all") {
    setRecallQuick(false);
    setSelected(null);
    setCollectionId(null);
    setRawFilter(filter);
    setPage("originals");
  }
  function showCollection(id: string) {
    setRecallQuick(false);
    setCollectionId(id);
    setSelected(null);
    setPage("collection");
  }

  async function archiveCollection(value: Collection, undo = false) {
    if (collectionLock.current) return;
    collectionLock.current = true;
    setCollectionBusy(true);
    setWindowError("");
    try {
      await call("navigation_archive_collection", {
        id: value.id,
        archived: !undo,
        expected: value.revision,
      });
      setArchiveConfirm(null);
      notify(
        undo
          ? message("workspace", "app.restoredCollection")
          : message("workspace", "app.removedCollectionNotice"),
        undo ? undefined : message("workspace", "collection.undo"),
        undo ? undefined : () => void archiveCollection({ ...value, revision: value.revision + 1 }, true),
        8000,
      );
      if (undo) showCollection(value.id);
      else {
        setRecallQuick(false);
        setPage("library");
        setCollectionId(null);
        setSelected(null);
      }
      refresh();
    } catch (e) {
      setWindowError(errorText(e));
    } finally {
      collectionLock.current = false;
      setCollectionBusy(false);
    }
  }

  async function openDesktop() {
    try {
      await flushDrafts();
      if (page === "topic" && topic) await desktop.update({ topic_id: topic.id });
      await call("desktop_open");
    } catch (e) {
      setWindowError(errorText(e));
    }
  }

  const collection = collections.find((c) => c.id === collectionId);
  const currentDiscussionControls =
    page === "topic" && discussionControls?.topicId === topic?.id ? discussionControls : null;
  const queryScope =
    page === "collection" ? collectionId : page === "topic" ? topic?.collection_id || null : null;
  const scopeName = collections.find((c) => c.id === queryScope)?.name || t("app.removedCollection");
  const topicCollection =
    page === "topic" ? collections.find((c) => c.id === topic?.collection_id) : undefined;
  const listCollectionId = page === "collection" ? collectionId || undefined : topicCollection?.id;
  const listIdentity =
    page === "trash" ? "trash" : listCollectionId ? `collection:${listCollectionId}` : "library";
  const reading = page === "topic" || !!selected;
  const pendingCount = vaultInfo?.pending_count ?? 0;

  return (
    <div className={`app-shell memory-app recall-workspace${sidebarHidden ? " sidebar-hidden" : ""}`}>
      <WorkspaceQuery
        session={`query:${recallQuick}`}
        bar={{
          triggerRef: recallTrigger,
          open: recallOpen,
          sidebarHidden,
          onToggleSidebar: () => setSidebarHidden((value) => !value),
          scopeLabel: queryScope ? scopeName : undefined,
          onOpen: openRecall,
          onClose: closeRecall,
          onNewDiscussion: newDiscussion,
          scope: queryScope && (
            <div className="recall-scope">
              <Icon name="folder" size={12} />
              <span>{t("app.scopedQuestion", { scope: scopeName })}</span>
              <button aria-label={t("app.allMemoriesAria")} onClick={showLibrary}>
                {t("app.allMemories")}
              </button>
            </div>
          ),
        }}
        form={{
          quick: recallQuick,
          sourceApp: recallQuick ? desktop.state?.source_app : "Memivy",
          draftKey: page === "topic" && topic ? `discussion:${topic.id}` : undefined,
          presentation: "query",
          focus: recallOpen ? recallFocus : 0,
          onReady: handoff?.target === "query" ? handoffReady : undefined,
          configured,
          onSettings: () => {
            setSettingsInitialPage("ai");
            setSettingsOpen(true);
          },
          onSubmit: submit,
          controls: page === "topic" ? currentDiscussionControls : undefined,
        }}
      />
      <WorkspaceSidebar
        page={page}
        topic={topic}
        topics={topics}
        selected={selected}
        pins={pins}
        collections={collections}
        collectionId={collectionId}
        pendingCount={pendingCount}
        onActivity={() => {
          setRecallQuick(false);
          setSelected(null);
          setPage("activity");
          setCollectionId(null);
        }}
        onOriginals={() => showOriginals("all")}
        onPin={openRecord}
        onCollection={showCollection}
        onNewCollection={() => setCollectionEditor("new")}
        onLibrary={showLibrary}
        onTrash={() => {
          setRecallQuick(false);
          setSelected(null);
          setPage("trash");
        }}
        onTopic={(nextTopic) => {
          setRecallQuick(false);
          if (page === "trash") setSelected(null);
          setTopic(nextTopic);
          setPage("topic");
          setTopicFocus((v) => v + 1);
        }}
        onDesktop={() => void openDesktop()}
        onSettings={() => setSettingsOpen(true)}
      />
      <PaneResizeHandle pane="sidebar" />
      <main className="main-workspace">
        {!native && <div className="preview-banner">{t("app.previewBanner")}</div>}
        <LanguageRecovery />
        <UpdateNotice />

        {page === "collection" && collection && (
          <section className="collection-header">
            <div>
              <span className="eyebrow">{t("app.collectionCount", { count: collection.count })}</span>
              <h1>{collection.name}</h1>
              {collection.description && <p>{collection.description}</p>}
            </div>
            <div className="toolbar-actions collection-header-actions">
              <button onClick={() => setCollectionPicker(collection)}>{t("app.chooseMemories")}</button>
              <MoreMenu>
                <button onClick={() => setContextExport({ collectionId: collection.id })}>
                  {t("contextExport.title")}
                </button>
                <button onClick={() => void startCheckup(collection.id)}>{t("list.checkup")}</button>
                <button onClick={() => setCollectionEditor(collection)}>{t("app.editCollection")}</button>
                <button className="danger-text" onClick={() => setArchiveConfirm(collection)}>
                  {t("app.removeCollection")}
                </button>
              </MoreMenu>
            </div>
          </section>
        )}
        <Toast />
        {restoreNotice && (
          <div className="restore-notice" role="status">
            {restoreNotice}
            <button aria-label={t("app.closeRestoreNotice")} onClick={() => setRestoreNotice("")}>
              ×
            </button>
          </div>
        )}
        <ErrorNotice text={windowError} />
        {page === "activity" ? (
          <Activity onOpenRecord={openRecord} />
        ) : page === "originals" ? (
          <RawInbox
            configured={configured}
            initialFilter={rawFilter}
            onOpenMemory={openRecord}
            onOpenTopic={(nextTopic) => {
              setTopic(nextTopic);
              setPage("topic");
              setTopicFocus((v) => v + 1);
            }}
            onSettings={() => {
              setSettingsInitialPage("ai");
              setSettingsOpen(true);
            }}
            onChanged={() => {
              void expireQueries(["vault_info", "library_query"])
                .then(() => call<VaultInfo>("vault_info"))
                .then((updated) => setVaultInfo(updated))
                .catch(() => {})
                .finally(() => refresh());
            }}
          />
        ) : (
          <div className={`library-layout ${reading ? "has-selection" : ""}`}>
            <PaneResizeHandle pane="list" targetKey={listIdentity} />
            <MemoryList
              key={listIdentity}
              collectionId={listCollectionId}
              trash={page === "trash"}
              active={page !== "topic"}
              selected={selected}
              pendingCount={pendingCount}
              compilingPending={compilingPending}
              onViewPending={() => showOriginals("pending")}
              onCompilePending={() => void compilePendingFromList()}
              onCheckup={() => void startCheckup(listCollectionId)}
              onSelect={(key, q) => {
                setRecallQuick(false);
                setSelected(key);
                setSelectedQuery(q);
                if (page === "topic" && listCollectionId) {
                  setCollectionId(listCollectionId);
                  setPage("collection");
                } else if (!["trash", "collection"].includes(page)) setPage("library");
              }}
              onCapture={newDiscussion}
              onRefresh={refresh}
              onCopyContext={() => setContextExport({ collectionId: listCollectionId })}
              onImport={!listCollectionId ? () => setImportOpen(true) : undefined}
            />
            {page === "topic" && topic ? (
              <div className="workspace-answer-pane">
                <div className="answer-navigation">
                  <button
                    onClick={() => {
                      if (topicCollection) showCollection(topicCollection.id);
                      else {
                        setSelected(null);
                        setSelectedQuery("");
                        showLibrary();
                      }
                    }}
                  >
                    <Icon name="chevron" size={13} />
                    {t("app.backToMemories")}
                  </button>
                  <span>
                    {topic.collection_id
                      ? t("app.topicScoped", {
                          name: topicCollection?.name || t("app.removedCollection"),
                        })
                      : null}
                  </span>
                </div>
                <Discussion
                  composerVisible={!recallOpen}
                  key={topic.id}
                  topic={topic}
                  quick={recallQuick}
                  sourceApp={recallQuick ? desktop.state?.source_app : "Memivy"}
                  focus={topicFocus}
                  onReady={handoff?.target === "topic" ? handoffReady : undefined}
                  onComposerControls={setDiscussionControls}
                  configured={configured}
                  onSettings={() => {
                    setSettingsInitialPage("ai");
                    setSettingsOpen(true);
                  }}
                  onCheckup={() => void startCheckup(topic.collection_id ?? undefined)}
                  onRefresh={refresh}
                  onOpenRecord={openRecord}
                />
              </div>
            ) : selected ? (
              <MemoryDetail
                key={keyOf(selected)}
                record={selected}
                collectionId={page === "collection" ? collectionId || undefined : undefined}
                onCopyContext={(selection) => setContextExport({ selection })}
                initialReceipt={
                  pendingReceipt?.key === keyOf(selected) ? pendingReceipt.receipt : null
                }
                query={selectedQuery}
                onChanged={(key, receipt) => {
                  if (key && keyOf(key) !== keyOf(selected)) {
                    setPage("library");
                    setCollectionId(null);
                    setSelectedQuery("");
                  }
                  refresh(key, receipt);
                }}
                onDiscuss={discuss}
                onOpenDiscussion={async (id) => {
                  try {
                    const next = await call<Topic>("discussion_topic", { id });
                    setRecallQuick(false);
                    setTopic(next);
                    setPage("topic");
                    setTopicFocus((value) => value + 1);
                  } catch (e) {
                    setWindowError(errorText(e));
                  }
                }}
                onBack={() =>
                  setSelected((current) =>
                    current && keyOf(current) === keyOf(selected) ? null : current,
                  )
                }
              />
            ) : (
              <section className="memory-detail-pane unselected">
                <Empty
                  title={
                    page === "trash"
                      ? t("app.emptyTrashTitle")
                      : page === "collection"
                        ? t("app.emptyCollectionTitle")
                        : t("app.emptyLibraryTitle")
                  }
                  text={page === "trash" ? t("app.emptyTrashText") : t("app.emptyDefaultText")}
                />
              </section>
            )}
          </div>
        )}
      </main>
      <ImportMemories
        open={importOpen}
        configured={configured}
        onClose={() => setImportOpen(false)}
        onChanged={refresh}
        onOpenRecord={openRecord}
        onOrganize={organizeImport}
        onOpenDiscussion={openImportDiscussion}
      />
      {contextExport && (
        <ContextExport
          collections={collections}
          collectionId={contextExport.collectionId}
          initialSelection={contextExport.selection}
          configured={configured}
          onClose={() => setContextExport(null)}
        />
      )}
      {settingsOpen && (
        <SettingsPanel
          initialPage={settingsInitialPage}
          onClose={() => setSettingsOpen(false)}
          onChanged={refresh}
          onVaultSwitched={() => {
            setSelected(null);
            setSelectedQuery("");
            setTopic(null);
            setCollectionId(null);
            setPendingReceipt(null);
            setRecallOpen(false);
            setRecallQuick(false);
            setContextExport(null);
            setPage("library");
            void expireQueries([
              "vault_info",
              "library_query",
              "library_detail",
              "raw_list",
              "navigation_collections",
              "navigation_pins",
              "library_topics",
            ])
              .then(() => call<VaultInfo>("vault_info"))
              .then((updated) => setVaultInfo(updated))
              .catch(() => {});
          }}
          onRestore={(id) => {
            setSettingsOpen(false);
            setRestoreId(id);
          }}
        />
      )}
      {collectionEditor && (
        <CollectionEditor
          value={collectionEditor === "new" ? undefined : collectionEditor}
          onSaved={(id) => {
            setCollectionEditor(null);
            showCollection(id);
            refresh();
          }}
          onClose={() => setCollectionEditor(null)}
        />
      )}
      {collectionPicker && (
        <CollectionPicker
          key={collectionPicker.id}
          collection={collectionPicker}
          onClose={() => setCollectionPicker(null)}
        />
      )}
      {archiveConfirm && (
        <Modal
          title={t("app.removeCollectionTitle")}
          onClose={() => {
            if (!collectionBusy) setArchiveConfirm(null);
          }}
        >
          <p>{t("app.removeCollectionBody", { name: archiveConfirm.name })}</p>
          <ErrorNotice text={windowError} />
          <div className="action-row">
            <button
              className="outline-button"
              disabled={collectionBusy}
              onClick={() => setArchiveConfirm(null)}
            >
              {t("collection.cancel")}
            </button>
            <button
              className="send-button"
              disabled={collectionBusy}
              onClick={() => void archiveCollection(archiveConfirm)}
            >
              {t("app.removeCollection")}
            </button>
          </div>
        </Modal>
      )}
      {vaultInfo?.legacy_db_status === "ready_to_migrate" && !upgradeSkipped && (
        <LegacyUpgradeModal
          info={vaultInfo}
          onCompleted={() => {
            setUpgradeSkipped(true);
            void expireQueries(["vault_info", "library_query", "raw_list", "navigation_collections"])
              .then(() => call<VaultInfo>("vault_info"))
              .then((updated) => {
                setVaultInfo(updated);
                refresh();
              })
              .catch(() => refresh());
          }}
          onSkip={() => setUpgradeSkipped(true)}
        />
      )}
    </div>
  );
}
