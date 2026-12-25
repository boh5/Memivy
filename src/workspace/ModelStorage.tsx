import { formatNumber } from "../i18n/format";
import { useState } from "react";
import { call, errorText, native } from "./api";
import { Modal, ErrorNotice } from "./components";
import type { Models } from "./modelTypes";
import type { VoiceStatus } from "./useVoice";
import { useTranslation } from "react-i18next";
import { useNotice } from "../i18n/react";

export default function ModelStorage({
  models,
  voice,
  onRefresh,
  onBusy,
}: {
  models: Models | null;
  voice: VoiceStatus | null;
  onRefresh: () => Promise<void>;
  onBusy: (b: boolean) => void;
}) {
  const { t } = useTranslation("settings");
  const [confirmClear, setConfirmClear] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useNotice();
  const downloaded = voice?.downloaded ?? 0;

  async function remove() {
    if (!confirmClear || busy) return;
    setBusy(true);
    onBusy(true);
    setError("");
    try {
      await call("models_clear", { kind: "voice" });
      await onRefresh();
      setConfirmClear(false);
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
      onBusy(false);
    }
  }

  return (
    <details>
      <summary>{t("storage.title")}</summary>
      <p className="field-help">{t("storage.description")}</p>
      <div className="setting-line">
        <div>
          <strong>Qwen3-ASR</strong>
          <p>
            {formatNumber(downloaded / 1e6)} MB ·{" "}
            {t(downloaded ? "storage.downloaded" : "storage.notDownloaded")}
          </p>
        </div>
        <button
          className="outline-button"
          disabled={!downloaded || busy || !native}
          onClick={() => setConfirmClear(true)}
        >
          {t("actions.deleteFile")}
        </button>
      </div>
      <ErrorNotice text={error} />
      {confirmClear && (
        <Modal
          title={t("storage.deleteDialogTitle")}
          onClose={() => {
            if (!busy) setConfirmClear(false);
          }}
        >
          <p>{t("storage.deleteDialogDescription", { size: formatNumber(downloaded / 1e6) })}</p>
          <p>
            {t(
              models?.voice.source === "local"
                ? "storage.localModelDisabled"
                : "storage.serviceUnaffected",
            )}
            {t("storage.contentRetained")}
          </p>
          <ErrorNotice text={error} />
          <div className="action-row">
            <button
              className="outline-button"
              disabled={busy}
              onClick={() => setConfirmClear(false)}
            >
              {t("actions.cancel")}
            </button>
            <button className="send-button" disabled={busy} onClick={() => void remove()}>
              {busy ? t("storage.deleting") : t("storage.deleteModelFile")}
            </button>
          </div>
        </Modal>
      )}
    </details>
  );
}
