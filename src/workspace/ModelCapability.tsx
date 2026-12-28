import { useEffect, useRef, useState } from "react";
import { call, errorText, native } from "./api";
import { ErrorNotice } from "./components";
import { Icon } from "../ui";
import {
  CLI_AGENTS,
  cliAgentMeta,
  cliModelOptions,
  modelNames,
  providerKeys,
  providerUrls,
  type CliAgent,
  type CliReasoningEffort,
  type DetectedCli,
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
  const autoCompileTouched = useRef(false);
  useEffect(() => {
    setAutoCompile(models.auto_compile ?? true);
    autoCompileTouched.current = false;
  }, [models.auto_compile, models.revision]);
  const [detectedClis, setDetectedClis] = useState<DetectedCli[] | null>(null);
  const [scanningCli, setScanningCli] = useState(false);
  const [customModelMode, setCustomModelMode] = useState(false);
  const agentModelsRef = useRef<Partial<Record<CliAgent, string | null>>>({});
  const lastEffortRef = useRef<CliReasoningEffort | null>(draft.cli_reasoning_effort ?? null);
  const [lastErrorCode, setLastErrorCode] = useState<string | null>(null);
  const [copiedCmd, setCopiedCmd] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useNotice();
  const serial = useRef(0);
  const active = useRef(false);
  const local = draft.source === "local";
  const cli = kind === "llm" && draft.source === "cli";
  const current = models[kind];
  const enabled = kind === "llm" ? !!current : !!voice?.enabled;
  const connectionReady = !!draft.base_url.trim();
  const selectedAgent: CliAgent = draft.cli_agent ?? "codex";
  const selectedCliInfo = detectedClis?.find((c) => c.agent === selectedAgent) ?? null;
  const cliBinaryReady =
    detectedClis === null || !!selectedCliInfo?.binary_path || !!draft.cli_binary_path?.trim();
  const cliReady = !!draft.cli_agent && cliBinaryReady;
  const validTest = test?.signature === JSON.stringify(draft) && test.revision === models.revision;
  const autoCompileChanged = kind === "llm" && autoCompile !== (models.auto_compile ?? true);
  const changed = validTest || autoCompileChanged || JSON.stringify(current) !== JSON.stringify(draft);
  const localReady = !!voice?.local_available;

  async function scanClis() {
    if (kind !== "llm") return;
    setScanningCli(true);
    try {
      const list = await call<DetectedCli[]>("cli_detect");
      setDetectedClis(Array.isArray(list) ? list : []);
    } catch {
      // Ignore detection failure in preview or unmocked test environments.
    } finally {
      setScanningCli(false);
    }
  }

  useEffect(() => {
    if (kind === "llm") {
      void scanClis();
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [kind]);

  useEffect(() => {
    if (!copiedCmd) return;
    const timer = setTimeout(() => setCopiedCmd(false), 1800);
    return () => clearTimeout(timer);
  }, [copiedCmd]);

  function edit(patch: Partial<Binding>) {
    serial.current++;
    setTest(null);
    setLastErrorCode(null);
    p.setDraft({ ...draft, ...patch });
  }

  async function run(work: () => Promise<void>) {
    if (active.current) return;
    active.current = true;
    setBusy(true);
    p.onBusy(true);
    setError("");
    setLastErrorCode(null);
    try {
      await work();
    } catch (e) {
      const code = e && typeof e === "object" && "code" in e && typeof e.code === "string" ? e.code : null;
      setLastErrorCode(code);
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
      const tested =
        draft.source === "cli"
          ? {
              ...draft,
              cli_agent: result.binding.cli_agent,
              cli_model: result.binding.cli_model,
              cli_binary_path: result.binding.cli_binary_path,
              cli_reasoning_effort: result.binding.cli_reasoning_effort,
            }
          : { ...result.binding, api_key: draft.api_key };
      p.setDraft(tested);
      setTest({
        token: result.token,
        signature: JSON.stringify(tested),
        revision: models.revision,
        message: result.message,
        message_params: result.message_params,
      });
      if (draft.source === "cli") {
        void scanClis();
      }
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
          ...(kind === "llm"
            ? disable
              ? { clearBinding: true }
              : { autoCompile }
            : {}),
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

  function selectCliAgent(agent: CliAgent) {
    if (agent === draft.cli_agent) return;
    agentModelsRef.current[selectedAgent] = draft.cli_model ?? null;
    if (cliAgentMeta[selectedAgent].supportsEffort) {
      lastEffortRef.current = draft.cli_reasoning_effort ?? null;
    }
    const restoredModel =
      agent in agentModelsRef.current
        ? agentModelsRef.current[agent] ?? null
        : current?.source === "cli" && current.cli_agent === agent
          ? current.cli_model ?? null
          : null;
    const nextEffort = cliAgentMeta[agent].supportsEffort ? lastEffortRef.current : null;
    setCustomModelMode(false);
    edit({ cli_agent: agent, cli_model: restoredModel, cli_reasoning_effort: nextEffort });
  }

  function switchLlmSource(nextSource: "cli" | "service") {
    if (nextSource === draft.source) return;
    if (nextSource === "cli") {
      const preferred =
        draft.cli_agent ??
        detectedClis?.find((c) => !!c.binary_path && c.auth_status === "authenticated")?.agent ??
        detectedClis?.find((c) => !!c.binary_path)?.agent ??
        "codex";
      setCustomModelMode(false);
      edit({ source: "cli", cli_agent: preferred });
      if (current?.source !== "cli" && !autoCompileTouched.current) {
        setAutoCompile(false);
      }
    } else {
      edit({ source: "service" });
      if (!autoCompileTouched.current) {
        setAutoCompile(models.auto_compile ?? true);
      }
    }
  }

  async function copyLoginCommand(cmd: string) {
    try {
      await navigator.clipboard?.writeText(cmd);
      setCopiedCmd(true);
    } catch {}
  }

  const loginCommand = selectedCliInfo?.login_command ?? cliAgentMeta[selectedAgent].loginCommand;
  const cliModels = cliModelOptions(selectedAgent, selectedCliInfo);
  const liveSyncedModels = (selectedCliInfo?.models?.length ?? 0) > 0;
  const currentCliModel = draft.cli_model?.trim() ?? "";
  const isKnownCliModel = currentCliModel !== "" && cliModels.some((m) => m.id === currentCliModel);
  const showCustomCliModel = customModelMode || (currentCliModel !== "" && !isKnownCliModel);
  const cliModelSelectValue = showCustomCliModel ? "__custom__" : currentCliModel;
  const showCliLoginHint =
    lastErrorCode === "cli_auth_required" ||
    (cliBinaryReady && selectedCliInfo?.auth_status === "login_required" && !validTest);
  const showCliMissingHint =
    detectedClis !== null && !selectedCliInfo?.binary_path && !draft.cli_binary_path?.trim();

  return (
    <>
      <div className="model-detail">
        {kind === "llm" && <p className="field-help">{t("capability.assistantDescription")}</p>}
        {kind === "llm" ? (
          <div className="model-mode-picker">
            {(["cli", "service"] as const).map((source) => (
              <button
                key={source}
                type="button"
                className={draft.source === source ? "selected" : ""}
                aria-pressed={draft.source === source}
                disabled={busy}
                onClick={() => switchLlmSource(source)}
              >
                <Icon name={source === "cli" ? "terminal" : "link"} />
                <span>
                  <strong>
                    {t(source === "cli" ? "capability.cliMode" : "capability.serviceModeLlm")}
                  </strong>
                  <small>
                    {t(
                      source === "cli"
                        ? "capability.cliModeDescription"
                        : "capability.serviceModeDescription",
                    )}
                  </small>
                </span>
                <i />
              </button>
            ))}
          </div>
        ) : (
          <div className="model-mode-picker">
            {(["local", "service"] as const).map((source) => (
              <button
                key={source}
                type="button"
                className={draft.source === source ? "selected" : ""}
                aria-pressed={draft.source === source}
                disabled={busy}
                onClick={() => {
                  if (source !== draft.source) edit({ source });
                }}
              >
                <Icon name={source === "local" ? "desktop" : "link"} />
                <span>
                  <strong>
                    {t(source === "local" ? "capability.localModel" : "capability.serviceModel")}
                  </strong>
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
        ) : cli ? (
          <>
            <div className="cli-section-header">
              <strong>{t("capability.cliSelectLabel")}</strong>
              <button
                type="button"
                className="model-text-button"
                disabled={!native || busy || scanningCli}
                onClick={() => void scanClis()}
              >
                <Icon name="refresh" size={13} />
                {scanningCli ? t("capability.cliScanning") : t("capability.cliRescan")}
              </button>
            </div>
            <div className="cli-agent-grid" role="radiogroup" aria-label={t("capability.cliSelectLabel")}>
              {CLI_AGENTS.map((agent) => {
                const meta = cliAgentMeta[agent];
                const info = detectedClis?.find((c) => c.agent === agent) ?? null;
                const installed = !!info?.binary_path;
                const selected = draft.cli_agent === agent;
                const statusKind = !installed
                  ? "missing"
                  : info?.auth_status === "authenticated"
                    ? "ready"
                    : info?.auth_status === "login_required"
                      ? "auth"
                      : "installed";
                const statusLabel =
                  statusKind === "ready"
                    ? t("capability.cliStatusReady")
                    : statusKind === "auth"
                      ? t("capability.cliStatusLoginRequired")
                      : statusKind === "installed"
                        ? t("capability.cliStatusInstalled")
                        : t("capability.cliNotInstalled");
                return (
                  <button
                    key={agent}
                    type="button"
                    role="radio"
                    aria-checked={selected}
                    className={`cli-agent-card${selected ? " selected" : ""}${!installed && detectedClis !== null ? " uninstalled" : ""}`}
                    disabled={busy}
                    onClick={() => selectCliAgent(agent)}
                  >
                    <span className="cli-agent-top">
                      <strong>{meta.name}</strong>
                      {detectedClis !== null && (
                        <span className={`cli-status-pill ${statusKind}`}>
                          <i aria-hidden="true" />
                          {statusLabel}
                        </span>
                      )}
                    </span>
                    <span className="cli-agent-sub">
                      <code>{meta.executable}</code>
                      {installed && info?.version ? <span>v{info.version}</span> : null}
                    </span>
                  </button>
                );
              })}
            </div>
            <div className="cli-model-field">
              <div className="cli-field-header">
                <strong>{t("capability.cliModelLabel")}</strong>
                {liveSyncedModels && (
                  <span className="cli-synced-pill">{t("capability.cliModelSynced")}</span>
                )}
              </div>
              <div className="cli-model-row">
                <Select
                  aria-label={t("capability.cliModelLabel")}
                  value={cliModelSelectValue}
                  disabled={busy}
                  onChange={(e) => {
                    const next = e.target.value;
                    if (next === "__custom__") {
                      setCustomModelMode(true);
                      return;
                    }
                    setCustomModelMode(false);
                    edit({ cli_model: next || null });
                  }}
                >
                  <option value="" data-meta={t("capability.cliRecommended")}>
                    {t("capability.cliDefaultModel")}
                  </option>
                  {cliModels.map((item) => (
                    <option
                      key={item.id}
                      value={item.id}
                      data-meta={item.detail ?? (item.label !== item.id ? item.id : undefined)}
                    >
                      {item.label}
                    </option>
                  ))}
                  <option value="__custom__">{t("capability.cliCustomModelOption")}</option>
                </Select>
                <button
                  type="button"
                  className="outline-button cli-test-button"
                  disabled={!native || busy || !cliReady}
                  onClick={() => void testModel()}
                >
                  {busy ? t("status.processing") : t("capability.testConnection")}
                </button>
              </div>
              {showCustomCliModel && (
                <input
                  id="cli-model-select"
                  className="cli-custom-model-input"
                  value={draft.cli_model ?? ""}
                  placeholder={t("capability.cliCustomModelPlaceholder", {
                    example: cliAgentMeta[selectedAgent].modelPlaceholder,
                  })}
                  autoComplete="off"
                  spellCheck={false}
                  disabled={busy}
                  onChange={(e) => edit({ cli_model: e.target.value || null })}
                />
              )}
            </div>
            {cliAgentMeta[selectedAgent].supportsEffort && (
              <div className="cli-effort-row">
                <strong id="cli-effort-label">{t("capability.cliEffortLabel")}</strong>
                <div
                  className="language-segments cli-effort-segments"
                  role="radiogroup"
                  aria-labelledby="cli-effort-label"
                >
                  {(
                    [
                      { value: "", key: "capability.cliEffortDefault" },
                      { value: "low", key: "capability.cliEffortLow" },
                      { value: "medium", key: "capability.cliEffortMedium" },
                      { value: "high", key: "capability.cliEffortHigh" },
                    ] as const
                  ).map((opt) => (
                    <label key={opt.value || "default"} className="language-option">
                      <input
                        type="radio"
                        name="cli-reasoning-effort"
                        value={opt.value}
                        checked={(draft.cli_reasoning_effort ?? "") === opt.value}
                        disabled={busy}
                        onChange={() => {
                          const next = (opt.value || null) as CliReasoningEffort | null;
                          lastEffortRef.current = next;
                          edit({ cli_reasoning_effort: next });
                        }}
                      />
                      <span>{t(opt.key)}</span>
                    </label>
                  ))}
                </div>
              </div>
            )}
            {validTest && (
              <p className="model-test-result cli-test-status" role="status">
                {translateCatalog(test.message, { ns: "errors", ...test.message_params })}
              </p>
            )}
            {showCliLoginHint && (
              <div className="cli-auth-hint">
                <span>{t("capability.cliLoginHint", { command: loginCommand })}</span>
                <div className="cli-auth-cmd-row">
                  <code>{loginCommand}</code>
                  <div className="cli-auth-actions">
                    <button
                      type="button"
                      className="outline-button"
                      onClick={() => void copyLoginCommand(loginCommand)}
                    >
                      <Icon name="copy" size={13} />
                      {copiedCmd ? t("capability.cliCopied") : t("capability.cliCopyCommand")}
                    </button>
                  </div>
                </div>
              </div>
            )}
            {showCliMissingHint && (
              <p className="cli-missing-hint">
                {t("capability.cliNotInstalledHint", { name: cliAgentMeta[selectedAgent].name })}
              </p>
            )}
          </>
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
                  current?.has_key &&
                    current.source === "service" &&
                    draft.provider === current.provider &&
                    draft.base_url === current.base_url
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
                : cli
                  ? "capability.cliPrivacy"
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
                <p>
                  {t(cli ? "capability.cliAutoOrganizeDescription" : "capability.autoOrganizeDescription")}
                </p>
              </div>
              <input
                type="checkbox"
                role="switch"
                className="settings-switch"
                aria-label={t("capability.autoOrganizeTitle")}
                checked={autoCompile}
                disabled={busy}
                onChange={(e) => {
                  autoCompileTouched.current = true;
                  setAutoCompile(e.target.checked);
                }}
              />
            </div>
            {cli ? (
              <details>
                <summary>{t("capability.advancedSettings")}</summary>
                <label>
                  {t("capability.cliBinaryPath")}
                  <input
                    value={draft.cli_binary_path ?? ""}
                    placeholder={selectedCliInfo?.binary_path ?? t("capability.cliBinaryPlaceholder")}
                    autoComplete="off"
                    spellCheck={false}
                    disabled={busy}
                    onChange={(e) => edit({ cli_binary_path: e.target.value || null })}
                  />
                </label>
              </details>
            ) : (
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
            )}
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
          {enabled ? (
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
            (kind === "llm"
              ? cli
                ? !cliReady
                : !connectionReady || !draft.model.trim()
              : !local && !validTest) ||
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
