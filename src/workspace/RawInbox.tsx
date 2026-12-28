import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { translateCatalog } from "../i18n";
import { message, renderMessage } from "../i18n/messages";
import { useNotice } from "../i18n/react";
import { Icon } from "../ui";
import {
  call,
  date,
  errorText,
  fullDate,
  native,
  sourceName,
  type Key,
  type RawCompileResult,
  type RawItem,
  type RawPage,
  type RawStatus,
  type Topic,
} from "./api";
import { Empty, ErrorNotice, Highlight, Modal, MoreMenu } from "./components";
import PaneResizeHandle from "./PaneResizeHandle";
import { expireQueries, useResourceVersion } from "./resources";
import { notify } from "./Toast";

export type RawFilter = "all" | "pending" | "compiled" | "compile_failed" | "skipped";

const filters = [
  ["all", "originals.filterAll"],
  ["pending", "originals.filterPending"],
  ["compiled", "originals.filterCompiled"],
  ["compile_failed", "originals.filterFailed"],
  ["skipped", "originals.filterSkipped"],
] as const;

function statusLabelKey(status: RawStatus) {
  switch (status) {
    case "pending":
      return "originals.statusPending" as const;
    case "compiling":
      return "originals.statusCompiling" as const;
    case "compiled":
      return "originals.statusCompiled" as const;
    case "compile_failed":
      return "originals.statusFailed" as const;
    case "raw_only":
      return "originals.statusRawOnly" as const;
    case "undone":
      return "originals.statusUndone" as const;
  }
}

export default function RawInbox({
  configured,
  initialFilter = "all",
  onOpenMemory,
  onOpenTopic,
  onSettings,
  onChanged,
}: {
  configured: boolean;
  initialFilter?: RawFilter;
  onOpenMemory: (key: Key) => void;
  onOpenTopic: (topic: Topic) => void;
  onSettings: () => void;
  onChanged: () => void;
}) {
  const { t } = useTranslation("workspace");
  const revision = useResourceVersion([{ domain: "raw" }, { domain: "memory" }, { domain: "vault" }]);
  const [filter, setFilter] = useState<RawFilter>(initialFilter);
  const [search, setSearch] = useState("");
  const [query, setQuery] = useState("");
  const [composing, setComposing] = useState(false);
  const [page, setPage] = useState<RawPage>({ items: [], next_offset: null, pending_count: 0 });
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState<"" | "compile" | "skip" | "trash" | "reveal">("");
  const [stopping, setStopping] = useState(false);
  const [trashConfirm, setTrashConfirm] = useState<RawItem | null>(null);
  const [error, setError] = useNotice();
  const [reload, setReload] = useState(0);
  const sequence = useRef(0);
  const lock = useRef(false);
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  useEffect(() => {
    setFilter(initialFilter);
  }, [initialFilter]);

  useEffect(() => {
    if (composing || query === search.trim()) return;
    const timer = setTimeout(() => setQuery(search.trim()), 160);
    return () => clearTimeout(timer);
  }, [composing, query, search]);

  useEffect(() => {
    const seq = ++sequence.current;
    setLoading(true);
    setError("");
    void call<RawPage>("raw_list", { filter, query, offset: 0, limit: 40 })
      .then((next) => {
        if (seq !== sequence.current) return;
        setPage(next);
        setSelectedId((current) =>
          current && next.items.some((item) => item.id === current) ? current : null,
        );
      })
      .catch((e) => {
        if (seq === sequence.current) setError(errorText(e));
      })
      .finally(() => {
        if (seq === sequence.current) setLoading(false);
      });
    return () => {
      sequence.current++;
    };
  }, [filter, query, revision, reload]);

  async function more() {
    if (loading || page.next_offset === null) return;
    const seq = sequence.current;
    setLoading(true);
    try {
      const next = await call<RawPage>("raw_list", {
        filter,
        query,
        offset: page.next_offset,
        limit: 40,
      });
      if (seq === sequence.current) {
        setPage((old) => ({
          ...next,
          items: [...new Map([...old.items, ...next.items].map((item) => [item.id, item])).values()],
        }));
      }
    } catch (e) {
      if (seq === sequence.current) setError(errorText(e));
    } finally {
      if (seq === sequence.current) setLoading(false);
    }
  }

  async function runAction(kind: "compile" | "skip" | "trash" | "reveal", work: () => Promise<void>) {
    if (lock.current) return;
    lock.current = true;
    setBusy(kind);
    setError("");
    try {
      await work();
    } catch (e) {
      setError(errorText(e));
    } finally {
      lock.current = false;
      setBusy("");
    }
  }

  async function compile(rawIds?: string[]) {
    if (!configured) {
      onSettings();
      return;
    }
    setStopping(false);
    await runAction("compile", async () => {
      try {
        const result = await call<RawCompileResult>("raw_compile", { rawIds: rawIds ?? null });
        await expireQueries(["raw_list", "library_query"]);
        setReload((v) => v + 1);
        onChanged();
        if (result.topic) {
          onOpenTopic(result.topic);
        } else if (result.compiled_count > 0) {
          notify(message("workspace", "originals.compiledNotice", { count: result.compiled_count }));
        }
      } finally {
        setStopping(false);
      }
    });
  }

  async function stopCompile() {
    if (busy !== "compile" || stopping) return;
    setStopping(true);
    try {
      await call("raw_compile_cancel");
    } catch {}
  }

  async function skip(rawId: string, skipValue: boolean) {
    await runAction("skip", async () => {
      await call("raw_skip", { rawId, skip: skipValue });
      await expireQueries(["raw_list"]);
      setReload((v) => v + 1);
      onChanged();
    });
  }

  async function trash(item: RawItem) {
    await runAction("trash", async () => {
      const result = await call<{ revision?: number } | null>("raw_trash", {
        rawId: item.id,
        confirmed: true,
      });
      setTrashConfirm(null);
      setSelectedId(null);
      await expireQueries(["raw_list", "library_query"]);
      setReload((v) => v + 1);
      onChanged();
      notify(
        message("workspace", "originals.trashedNotice"),
        message("workspace", "collection.undo"),
        () => {
          void call("library_action", {
            action: {
              action: "restore",
              key: { kind: "raw", id: item.id, rel_path: item.rel_path },
              ...(result?.revision !== undefined ? { revision: result.revision } : {}),
            },
          })
            .then(async () => {
              await expireQueries(["raw_list", "vault_info", "library_query"]);
              notify(message("workspace", "originals.restoredNotice"));
              if (mounted.current) {
                setReload((v) => v + 1);
                onChanged();
              }
            })
            .catch((e) =>
              notify(message("workspace", "originals.undoTrashFailed", { error: errorText(e) })),
            );
        },
        8000,
      );
    });
  }

  const selected = page.items.find((item) => item.id === selectedId) ?? null;

  return (
    <div className={`library-layout ${selected ? "has-selection" : ""}`}>
      <PaneResizeHandle pane="list" targetKey="originals" />
      <section className="library-list-pane" aria-label={t("originals.aria")}>
        <div className="library-list-heading">
          <h1>{t("originals.title")}</h1>
          {(page.pending_count > 0 || busy === "compile") && (
            <div className="raw-compile-actions">
              {busy === "compile" ? (
                <button
                  type="button"
                  className="toolbar-button"
                  disabled={stopping}
                  onClick={() => void stopCompile()}
                >
                  <Icon name="stop" size={12} />
                  {stopping ? t("originals.stopping") : t("originals.stopOrganize")}
                </button>
              ) : (
                <button
                  className="toolbar-button raw-compile-all"
                  disabled={!!busy}
                  onClick={() => void compile()}
                >
                  <Icon name="spark" size={13} />
                  {t("originals.compileAll", { count: page.pending_count })}
                </button>
              )}
            </div>
          )}
        </div>
        <div className="library-search">
          <Icon name="search" size={15} />
          <input
            type="search"
            aria-label={t("originals.searchPlaceholder")}
            placeholder={t("originals.searchPlaceholder")}
            value={search}
            maxLength={512}
            onChange={(e) => setSearch(e.target.value)}
            onCompositionStart={() => setComposing(true)}
            onCompositionEnd={() => setComposing(false)}
          />
          {search && (
            <button
              type="button"
              className="icon-button"
              aria-label={t("list.clearSearch")}
              onClick={() => {
                setSearch("");
                setQuery("");
              }}
            >
              <Icon name="close" size={14} />
            </button>
          )}
        </div>
        <div className="raw-filter-pills" role="tablist" aria-label={t("list.filter")}>
          {filters.map(([id, labelKey]) => (
            <button
              key={id}
              type="button"
              role="tab"
              aria-selected={filter === id}
              className={`raw-filter-pill${filter === id ? " active" : ""}`}
              onClick={() => setFilter(id)}
            >
              {t(labelKey)}
              {id === "pending" && page.pending_count > 0 && (
                <span className="pending-count-pill">{page.pending_count}</span>
              )}
            </button>
          ))}
        </div>
        <ErrorNotice text={error} />
        <div className="library-rows" aria-busy={loading}>
          {page.items.map((item) => (
            <button
              key={item.id}
              type="button"
              data-raw-id={item.id}
              aria-current={selectedId === item.id ? "true" : undefined}
              className={`library-row ${selectedId === item.id ? "selected" : ""}`}
              onClick={() => setSelectedId(item.id)}
            >
              <div className="row-title raw-row-heading">
                <strong>
                  <Highlight text={item.title || item.snippet} query={query} />
                </strong>
                <span className={`raw-status-badge status-${item.status}`}>
                  {t(statusLabelKey(item.status))}
                </span>
              </div>
              {item.title && (
                <p>
                  <Highlight text={item.snippet} query={query} />
                </p>
              )}
              <div className="row-meta">
                <span>{sourceName(item.origin)}</span>
                <time>{date(item.created_at)}</time>
              </div>
            </button>
          ))}
          {!loading && !page.items.length && !error && (
            <Empty
              title={
                filter === "all" && !query
                  ? t("originals.emptyTitle")
                  : t("originals.emptyFilteredTitle")
              }
              text={
                filter === "all" && !query
                  ? t("originals.emptyText")
                  : t("originals.emptyFilteredText")
              }
            />
          )}
          {loading && !page.items.length && (
            <p className="list-progress" role="status">
              {t("list.loading")}
            </p>
          )}
          {page.next_offset !== null && (
            <button className="load-more" disabled={loading} onClick={() => void more()}>
              {t("list.loadMore")}
            </button>
          )}
        </div>
      </section>

      {selected ? (
        <section className="memory-detail-pane" aria-label={t("originals.detailAria")}>
          <div className="memory-detail-toolbar">
            <button className="detail-back" onClick={() => setSelectedId(null)}>
              <Icon name="chevron" size={15} />
              {t("detail.backToList")}
            </button>
            <span className={`raw-status-badge status-${selected.status}`}>
              {t(statusLabelKey(selected.status))}
            </span>
            <div className="toolbar-actions">
              {(selected.status === "pending" ||
                selected.status === "compiling" ||
                selected.status === "compile_failed" ||
                selected.status === "raw_only" ||
                selected.status === "undone") &&
                (busy === "compile" ? (
                  <button
                    type="button"
                    className="detail-discuss-action"
                    disabled={stopping}
                    onClick={() => void stopCompile()}
                  >
                    <Icon name="stop" size={13} />
                    {stopping ? t("originals.stopping") : t("originals.stopOrganize")}
                  </button>
                ) : selected.status !== "compiling" ? (
                  <button
                    className="detail-discuss-action"
                    disabled={!!busy}
                    onClick={() => void compile([selected.id])}
                  >
                    <Icon name="spark" size={14} />
                    {selected.status === "compile_failed"
                      ? t("originals.retryOrganize")
                      : selected.status === "raw_only" || selected.status === "undone"
                        ? t("originals.reorganize")
                        : t("originals.organizeOne")}
                  </button>
                ) : null)}
              {(selected.status === "pending" || selected.status === "compile_failed") && (
                <button disabled={!!busy} onClick={() => void skip(selected.id, true)}>
                  {t("originals.skip")}
                </button>
              )}
              <MoreMenu>
                <button
                  disabled={!!busy || !native}
                  onClick={() =>
                    void runAction("reveal", () => call<void>("vault_reveal", { relPath: selected.rel_path }))
                  }
                >
                  {t("originals.revealInFinder")}
                </button>
                <button
                  className="danger-text"
                  disabled={!!busy}
                  onClick={() => setTrashConfirm(selected)}
                >
                  {t("originals.moveToTrash")}
                </button>
              </MoreMenu>
            </div>
          </div>
          <div className="memory-detail-scroll">
            <header className="memory-title-block">
              <h1>{selected.title || sourceName(selected.origin)}</h1>
              <span className="eyebrow">
                {sourceName(selected.origin)} · {fullDate(selected.created_at)}
              </span>
            </header>
            <div className="memory-reading-content">
              {selected.status === "compile_failed" && selected.error_code && (
                <ErrorNotice
                  text={renderMessage(errorText({ code: selected.error_code }), translateCatalog)}
                />
              )}
              {!configured && selected.status === "pending" && (
                <p className="field-help">
                  {t("originals.connectModelToOrganize")}{" "}
                  <button className="quiet" onClick={onSettings}>
                    {t("nav.settings")}
                  </button>
                </p>
              )}
              {selected.compiled_pages.length > 0 && (
                <div className="raw-compiled-links">
                  <span>{t("originals.compiledInto")}</span>
                  {selected.compiled_pages.map((target) => (
                    <button
                      key={target.id}
                      className="collection-tag raw-compiled-link"
                      onClick={() =>
                        onOpenMemory({ kind: "memory", id: target.id, rel_path: target.rel_path })
                      }
                    >
                      <Icon name="book" size={12} />
                      {target.title}
                    </button>
                  ))}
                </div>
              )}
              {selected.context && <p className="field-help">{selected.context}</p>}
              <div className="readable-text">
                <Highlight text={selected.text} query={query} />
              </div>
              {selected.origin.project && (
                <p className="source-metadata">
                  {t("detail.project", { project: selected.origin.project })}
                </p>
              )}
              {selected.origin.uri && (
                <p className="source-metadata">
                  {t("detail.attachedSource", { uri: selected.origin.uri })}
                </p>
              )}
            </div>
          </div>
        </section>
      ) : (
        <section className="memory-detail-pane unselected">
          <Empty
            title={t("originals.selectPromptTitle")}
            text={t("originals.selectPromptText")}
          />
        </section>
      )}

      {trashConfirm && (
        <Modal
          title={t("originals.trashTitle")}
          onClose={() => {
            if (!busy) setTrashConfirm(null);
          }}
        >
          <p>
            {trashConfirm.compiled_pages.length > 0
              ? t("originals.trashCompiledBody", {
                  pages: trashConfirm.compiled_pages.map((p) => p.title).join(" / "),
                })
              : t("originals.trashBody")}
          </p>
          <ErrorNotice text={error} />
          <div className="action-row">
            <button
              className="outline-button"
              data-modal-autofocus
              disabled={!!busy}
              onClick={() => setTrashConfirm(null)}
            >
              {t("detail.cancel")}
            </button>
            <button
              className="send-button destructive"
              disabled={!!busy}
              onClick={() => void trash(trashConfirm)}
            >
              {busy === "trash" ? t("detail.processing") : t("originals.moveToTrash")}
            </button>
          </div>
        </Modal>
      )}
    </div>
  );
}
