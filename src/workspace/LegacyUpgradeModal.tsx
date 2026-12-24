import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { formatNumber } from "../i18n/format";
import { useNotice } from "../i18n/react";
import { call, errorText, type VaultInfo, type VaultMigrateResult } from "./api";
import { ErrorNotice, Modal } from "./components";

export default function LegacyUpgradeModal({
  info,
  onCompleted,
  onSkip,
}: {
  info: VaultInfo;
  onCompleted: () => void;
  onSkip: () => void;
}) {
  const { t } = useTranslation("workspace");
  const [cleanCache, setCleanCache] = useState(info.obsolete_embedding_cache_bytes > 0);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<VaultMigrateResult | null>(null);
  const [error, setError] = useNotice();
  const lock = useRef(false);

  async function migrate() {
    if (lock.current) return;
    lock.current = true;
    setBusy(true);
    setError("");
    try {
      const migrated = await call<VaultMigrateResult>("vault_migrate_legacy", {
        targetPath: null,
        cleanObsoleteEmbeddingCache: cleanCache && info.obsolete_embedding_cache_bytes > 0,
      });
      setResult(migrated);
    } catch (e) {
      setError(errorText(e));
    } finally {
      lock.current = false;
      setBusy(false);
    }
  }

  return (
    <Modal
      title={result ? t("upgrade.doneTitle") : t("upgrade.title")}
      onClose={() => {
        if (busy) return;
        if (result) onCompleted();
        else onSkip();
      }}
    >
      {result ? (
        <>
          <p>
            {t("upgrade.doneBody", {
              memories: result.migrated_wiki,
              originals: result.migrated_raw,
              path: result.backup_path,
            })}
          </p>
          {result.freed_embedding_bytes > 0 && (
            <p className="field-help">
              {t("upgrade.doneFreed", { size: formatNumber(result.freed_embedding_bytes / 1e6) })}
            </p>
          )}
          <div className="action-row">
            <button className="send-button" data-modal-autofocus onClick={onCompleted}>
              {t("upgrade.enterWorkspace")}
            </button>
          </div>
        </>
      ) : (
        <>
          <p>
            {t("upgrade.body", {
              memories: info.legacy_counts?.memories ?? 0,
              captures: info.legacy_counts?.captures ?? 0,
              path: info.path,
            })}
          </p>
          {info.obsolete_embedding_cache_bytes > 0 && (
            <label className="checkbox-label">
              <input
                type="checkbox"
                checked={cleanCache}
                disabled={busy}
                onChange={(e) => setCleanCache(e.target.checked)}
              />
              <span>
                {t("upgrade.cleanCache", {
                  size: formatNumber(info.obsolete_embedding_cache_bytes / 1e6),
                })}
              </span>
            </label>
          )}
          <ErrorNotice text={error} />
          {busy && (
            <p className="field-help" role="status">
              {t("upgrade.importing")}
            </p>
          )}
          <div className="action-row">
            <button
              className="send-button"
              data-modal-autofocus
              disabled={busy}
              onClick={() => void migrate()}
            >
              {busy ? t("upgrade.importing") : t("upgrade.start")}
            </button>
            <button className="outline-button" disabled={busy} onClick={onSkip}>
              {t("upgrade.skip")}
            </button>
          </div>
        </>
      )}
    </Modal>
  );
}
