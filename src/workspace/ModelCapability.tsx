import { useEffect, useRef, useState } from "react";
import { call, errorText, native } from "./api";
import { ErrorNotice } from "./components";
import { Icon } from "../ui";
import {
  modelNames,
  providerKeys,
  providerUrls,
  type Provider,
  type Binding,
  type Models,
  type Kind,
} from "./modelTypes";
import type { VoiceStatus } from "./useVoice";
import VoiceSettings from "./VoiceSettings";
import Select from "./Select";
import { useTranslation } from "react-i18next";
import { useNotice } from "../i18n/react";
import { translateCatalog } from "../i18n";

type Props = {
  kind: Kind;
  models: Models;
  draft: Binding;
  setDraft: (b: Binding) => void;
  voice: VoiceStatus | null;
  onSaved: (m: Models) => void;
  onModels: (m: Models) => void;
  onReconcile?: (m: Models) => void;
  onRefresh: () => Promise<void>;
  onDesktop: () => void;
  onBusy: (v: boolean) => void;
};

export default function ModelCapability(p: Props) {
  const { kind, models, draft, voice } = p;
  const { t } = useTranslation("settings");
  type TestResult = { binding: Binding; token: string | null; message: string; message_params: Record<string, number> };
  type TestState = { token: string | null; signature: string; revision: string; message: string; message_params: Record<string, number> };
  const [test, setTest] = useState<TestState | null>(null);
  const [autoCompile, setAutoCompile] = useState<boolean>(models.auto_compile ?? true);
  useEffect(() => {
    setAutoCompile(models.auto_compile ?? true);
  }, [models.auto_compile, models.revision]);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useNotice();
  const serial = useRef(0);
  const active = useRef(false);
  const local = draft.source === "local";
  const current = models[kind];
  const enabled = kind === "llm" ? !!current : !!voice?.enabled;
  const connectionReady = !!draft.base_url.trim();
  const validTest = test?.signature === JSON.stringify(draft) && test.revision === models.revision;
  const autoCompileChanged = kind === "llm" && autoCompile !== (models.auto_compile ?? true);
  const changed = validTest || autoCompileChanged || JSON.stringify(current) !== JSON.stringify(draft);
  const localReady = !!voice?.local_available;

  function edit(patch: Partial<Binding>) {
    serial.current++;
    setTest(null);
    p.setDraft({ ...draft, ...patch });
  }

  async function run(work: () => Promise<void>) {
    if (active.current) return;
    active.current = true;
    setBusy(true);
    p.onBusy(true);
    setError("");
    try {
      await work();
    } catch (e) {
      setError(errorText(e));
    } finally {
      active.current = false;
      setBusy(false);
      p.onBusy(false);
    }
  }

  async function testModel() {
    const n = ++serial.current;
    await run(async () => {
      const result = await call<TestResult>("models_test", {
        revision: models.revision,
        kind,
        binding: draft,
      });
      if (n !== serial.current) return;
      const tested = { ...result.binding, api_key: draft.api_key };
      p.setDraft(tested);
      setTest({
        token: result.token,
        signature: JSON.stringify(tested),
        revision: models.revision,
        message: result.message,
        message_params: result.message_params,
      });
    });
  }

  async function apply(disable = false) {
    await run(async () => {
      try {
        const m = await call<Models>("models_apply", {
          revision: models.revision,
          kind,
          binding: disable ? null : draft,
          token: validTest ? test?.token : null,
          confirmed: false,
          ...(kind === "llm" ? { autoCompile } : {}),
        });
        await p.onRefresh();
        p.onSaved(m);
      } catch (e) {
        try {
          p.onReconcile?.(await call<Models>("models_load"));
          await p.onRefresh();
        } catch {}
        throw e;
      }
    });
  }

  return (
    <>
      <div className="model-detail">
        {kind === "llm" && <p className="field-help">{t("capability.assistantDescription")}</p>}
        {kind !== "llm" && (
          <div className="model-mode-picker">
            {(["local", "service"] as const).map((source) => (
              <button
                key={source}
                className={draft.source === source ? "selected" : ""}
                aria-pressed={draft.source === source}
                disabled={busy}
                onClick={() => {
                  if (source !== draft.source) edit({ source });
                }}
              >
                <Icon name={source === "local" ? "desktop" : "link"} />
                <span>
                  <strong>{t(source === "local" ? "capability.localModel" : "capability.serviceModel")}</strong>
                </span>
                <i />
              </button>
            ))}
          </div>
        )}
        {local ? (
          <div className="model-local-card">
            <strong>Qwen3-ASR · 0.6B Q8</strong>
            <p>{t("capability.voiceLocalDescription")}</p>
            <span className="model-local-status">
              {t(localReady ? "capability.downloadedOffline" : "capability.downloadOnFirstUse")}
            </span>
          </div>
        ) : (
          <>
            {kind === "llm" && (
              <label>
                {t("capability.provider")}
                <Select
                  aria-label={t("capability.provider")}
                  value={draft.provider}
                  disabled={busy}
                  onChange={(e) => {
                    const provider = e.target.value as Provider;
                    edit({
                      provider,
                      api_key: "",
                      has_key: false,
                      base_url:
                        !draft.base_url || Object.values(providerUrls).includes(draft.base_url)
                          ? providerUrls[provider]
                          : draft.base_url,
                    });
                  }}
                >
                  {(Object.keys(providerKeys) as Provider[]).map((provider) => (
                    <option key={provider} value={provider}>
                      {t(providerKeys[provider])}
                    </option>
                  ))}
                </Select>
              </label>
            )}
            <label>
              {t("capability.apiAddress")}
              <input
                type="url"
                value={draft.base_url}
                placeholder={kind === "llm" ? providerUrls[draft.provider] : "https://example.com/v1"}
                autoComplete="off"
                spellCheck={false}
                disabled={busy}
                onChange={(e) => edit({ base_url: e.target.value, api_key: null })}
              />
            </label>
            <label>
              {t("capability.modelName")}
              <input
                value={draft.model}
                placeholder={t(
                  kind === "voice" ? "capability.voiceModelPlaceholder" : "capability.llmModelPlaceholder",
                )}
                disabled={busy}
                autoComplete="off"
                onChange={(e) => edit({ model: e.target.value })}
              />
            </label>
            <label>
              API Key
              <input
                type="password"
                value={draft.api_key ?? ""}
                placeholder={t(
                  current?.has_key && draft.provider === current.provider && draft.base_url === current.base_url
                    ? "capability.savedKeyPlaceholder"
                    : "capability.emptyKeyPlaceholder",
                )}
                autoComplete="new-password"
                disabled={busy}
                onChange={(e) => edit({ api_key: e.target.value || null })}
              />
            </label>
            <button
              className="outline-button"
              disabled={!native || busy || !connectionReady || !draft.model.trim()}
              onClick={() => void testModel()}
            >
              {busy ? t("status.processing") : t("capability.testConnection")}
            </button>
            {validTest && (
              <p className="model-test-result" role="status">
                {translateCatalog(test.message, { ns: "errors", ...test.message_params })}
              </p>
            )}
          </>
        )}
        <p className="model-privacy">
          <Icon name="lock" size={14} />
          <span>
            {t(
              local
                ? "capability.localPrivacy"
                : kind === "voice"
                  ? "capability.voicePrivacy"
                  : "capability.llmPrivacy",
            )}
          </span>
        </p>
        {kind === "llm" && (
          <>
            <div className="setting-line">
              <div>
                <strong>{t("capability.autoOrganizeTitle")}</strong>
                <p>{t("capability.autoOrganizeDescription")}</p>
              </div>
              <input
                type="checkbox"
                role="switch"
                className="settings-switch"
                aria-label={t("capability.autoOrganizeTitle")}
                checked={autoCompile}
                disabled={busy}
                onChange={(e) => setAutoCompile(e.target.checked)}
              />
            </div>
            <details>
              <summary>{t("capability.advancedSettings")}</summary>
              <div className="setting-line">
                <div>
                  <strong>{t("capability.fastResponse")}</strong>
                  <p>{t("capability.reasoningDescription")}</p>
                </div>
                <input
                  type="checkbox"
                  role="switch"
                  className="settings-switch"
                  aria-label={t("capability.fastResponse")}
                  checked={draft.disable_reasoning}
                  disabled={busy}
                  onChange={(e) => edit({ disable_reasoning: e.target.checked })}
                />
              </div>
              <label>
                {t("capability.outputTokenLimit")}
                <input
                  type="number"
                  min={1}
                  max={1048576}
                  value={draft.max_output_tokens ?? ""}
                  placeholder={draft.provider === "anthropic" ? "4096" : t("capability.providerDefault")}
                  disabled={busy}
                  onChange={(e) =>
                    edit({ max_output_tokens: e.target.value ? Number(e.target.value) : null })
                  }
                />
              </label>
              {draft.provider === "openai_compatible" && (
                <fieldset className="model-parameter" disabled={busy}>
                  <legend>{t("capability.outputTokenParameter")}</legend>
                  <div className="model-parameter-options">
                    {(["max_tokens", "max_completion_tokens"] as const).map((value) => (
                      <label key={value}>
                        <input
                          type="radio"
                          name="output-token-parameter"
                          value={value}
                          checked={draft.output_token_parameter === value}
                          onChange={() => edit({ output_token_parameter: value })}
                        />
                        <span>{value === "max_tokens" ? value : t("capability.maxCompletionTokens")}</span>
                      </label>
                    ))}
                  </div>
                </fieldset>
              )}
            </details>
          </>
        )}
        {kind === "voice" && (
          <>
            {local && <VoiceSettings />}
            <div className="setting-line">
              <div>
                <strong>{t("voice.shortcutTitle")}</strong>
              </div>
              <button className="model-text-button" disabled={busy} onClick={p.onDesktop}>
                {t("voice.changeShortcut")} →
              </button>
            </div>
          </>
        )}
        <ErrorNotice text={error} />
      </div>
      <footer className="model-footer">
        <span>
          {enabled && kind !== "llm" ? (
            <button
              className="model-text-button"
              disabled={busy || !native}
              onClick={() => void apply(true)}
            >
              {t("capability.disable", { model: t(modelNames[kind]) })}
            </button>
          ) : null}
        </span>
        <button
          className="send-button"
          disabled={
            busy ||
            !native ||
            (kind === "llm" ? !connectionReady || !draft.model.trim() : !local && !validTest) ||
            (!changed && enabled)
          }
          onClick={() => void apply()}
        >
          {busy
            ? t("status.processing")
            : kind === "llm"
              ? t("actions.saveSettings")
              : enabled
                ? t("actions.applySettings")
                : t("capability.enable", { model: t(modelNames[kind]) })}
        </button>
      </footer>
    </>
  );
}
