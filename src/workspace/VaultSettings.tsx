import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { formatNumber } from "../i18n/format";
import { message } from "../i18n/messages";
import { useNotice } from "../i18n/react";
import { Icon } from "../ui";
import { call, errorText, native, type VaultInfo, type VaultMigrateResult } from "./api";
import { ErrorNotice, Modal } from "./components";
import { useResourceVersion } from "./resources";

export default function VaultSettings({
  disabled,
  onBusyChange,
  onChanged,
  onVaultSwitched,
}: {
  disabled: boolean;
  onBusyChange: (busy: boolean) => void;
  onChanged: () => void;
  onVaultSwitched?: () => void;
}) {
  const { t } = useTranslation("settings");
  const revision = useResourceVersion([{ domain: "vault" }, { domain: "memory" }, { domain: "raw" }]);
  const [info, setInfo] = useState<VaultInfo | null>(null);
  const [busy, setBusy] = useState(false);
  const [pickerOpen, setPickerOpen] = useState(false);
  const [cleanCache, setCleanCache] = useState(false);
  const [error, setError] = useNotice();
  const [notice, setNotice] = useNotice();
  const lock = useRef(false);

  useEffect(() => {
    let alive = true;
    void call<VaultInfo>("vault_info")
      .then((value) => {
        if (alive) setInfo(value);
      })
      .catch((e) => {
        if (alive) setError(errorText(e));
      });
    return () => {
      alive = false;
    };
  }, [revision]);

  async function run(work: () => Promise<void>) {
    if (lock.current || disabled) return;
    lock.current = true;
    setBusy(true);
    onBusyChange(true);
    setError("");
    setNotice("");
    try {
      await work();
    } catch (e) {
      setError(errorText(e));
    } finally {
      lock.current = false;
      setBusy(false);
      onBusyChange(false);
    }
  }

  async function pick(mode: "move" | "switch") {
    await run(async () => {
      const next = await call<VaultInfo | null>("vault_pick_folder", { mode });
      if (next) {
        setInfo(next);
        setPickerOpen(false);
        setNotice(message("settings", "vault.locationChanged", { path: next.path }));
        if (mode === "switch") onVaultSwitched?.();
        onChanged();
      }
    });
  }

  async function migrateLegacy() {
    await run(async () => {
      const result = await call<VaultMigrateResult>("vault_migrate_legacy", {
        targetPath: null,
        cleanObsoleteEmbeddingCache: cleanCache && (info?.obsolete_embedding_cache_bytes ?? 0) > 0,
      });
      const updated = await call<VaultInfo>("vault_info");
      setInfo(updated);
      setNotice(
        message("settings", "vault.legacyDone", {
          memories: result.migrated_wiki,
          originals: result.migrated_raw,
          path: result.backup_path,
        }),
      );
      onVaultSwitched?.();
      onChanged();
    });
  }

  return (
    <section className="settings-section vault-settings">
      <h3>{t("vault.title")}</h3>
      <p>{t("vault.description")}</p>
      <ErrorNotice text={error} />
      {notice && (
        <p className="settings-result" role="status">
          {notice}
        </p>
      )}
      {info && (
        <>
          <div className="vault-location-card">
            <div className="vault-location-meta">
              <strong>{t("vault.pathLabel")}</strong>
              <code className="vault-path">{info.path}</code>
              <p className="vault-stats">
                {t("vault.stats", {
                  memories: info.wiki_count,
                  originals: info.raw_count,
                  pending: info.pending_count,
                })}
              </p>
            </div>
            <div className="action-row vault-actions">
              <button
                className="outline-button"
                disabled={disabled || busy || !native}
                onClick={() => void run(() => call<void>("vault_reveal", { relPath: null }))}
              >
                <Icon name="external" size={13} />
                {t("vault.revealInFinder")}
              </button>
              <button
                className="outline-button"
                disabled={disabled || busy || !native}
                onClick={() => {
                  setError("");
                  setPickerOpen(true);
                }}
              >
                {t("vault.changeLocation")}
              </button>
            </div>
          </div>
          {info.tcc_protected && (
            <p className="workspace-warning vault-notice" role="status">
              {t("vault.tccWarning")}
            </p>
          )}
          {info.synced_folder_kind !== "none" && (
            <p className="field-help vault-sync-notice" role="status">
              {t("vault.cloudSyncNotice")}
            </p>
          )}
          {info.legacy_db_status === "ready_to_migrate" && (
            <div className="workspace-warning vault-legacy-card">
              <strong>{t("vault.legacyTitle")}</strong>
              <p>
                {t("vault.legacyDescription", {
                  memories: info.legacy_counts?.memories ?? 0,
                  captures: info.legacy_counts?.captures ?? 0,
                })}
              </p>
              {info.obsolete_embedding_cache_bytes > 0 && (
                <label className="checkbox-label">
                  <input
                    type="checkbox"
                    checked={cleanCache}
                    disabled={disabled || busy}
                    onChange={(e) => setCleanCache(e.target.checked)}
                  />
                  <span>
                    {t("upgrade.cleanCache", {
                      ns: "workspace",
                      size: formatNumber(info.obsolete_embedding_cache_bytes / 1e6),
                    })}
                  </span>
                </label>
              )}
              <div className="action-row">
                <button
                  className="send-button"
                  disabled={disabled || busy || !native}
                  onClick={() => void migrateLegacy()}
                >
                  {busy ? t("status.processing") : t("vault.legacyAction")}
                </button>
              </div>
            </div>
          )}
        </>
      )}
      {busy && <p role="status">{t("vault.working")}</p>}
      {pickerOpen && (
        <Modal
          title={t("vault.changeDialogTitle")}
          onClose={() => {
            if (!busy) {
              setError("");
              setPickerOpen(false);
            }
          }}
        >
          <p>{t("vault.changeDialogDescription")}</p>
          <div className="vault-mode-choices">
            <div className="setting-line">
              <div>
                <strong>{t("vault.moveCurrentTitle")}</strong>
                <p>{t("vault.moveCurrentDescription")}</p>
              </div>
              <button
                className="send-button"
                disabled={busy}
                data-modal-autofocus
                onClick={() => void pick("move")}
              >
                {t("vault.moveAction")}
              </button>
            </div>
            <div className="setting-line">
              <div>
                <strong>{t("vault.switchFolderTitle")}</strong>
                <p>{t("vault.switchFolderDescription")}</p>
              </div>
              <button
                className="outline-button"
                disabled={busy}
                onClick={() => void pick("switch")}
              >
                {t("vault.switchAction")}
              </button>
            </div>
          </div>
          <p className="field-help">{t("vault.tccWarning")}</p>
          <ErrorNotice text={error} />
          <div className="action-row">
            <button
              className="quiet"
              disabled={busy}
              onClick={() => {
                setError("");
                setPickerOpen(false);
              }}
            >
              {t("actions.cancel")}
            </button>
          </div>
        </Modal>
      )}
    </section>
  );
}
