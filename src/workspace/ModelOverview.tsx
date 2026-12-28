import { useTranslation } from "react-i18next";
import { Icon } from "../ui";
import { native } from "./api";
import { cliAgentMeta, cliModelDisplayName, modelNames, type Kind, type Models } from "./modelTypes";
import type { VoiceStatus } from "./useVoice";

/** Presentation only. Settings owns model reads, drafts and navigation. */
export default function ModelOverview({
  models,
  voice,
  disabled,
  onConfigure,
  onToggleAutoCompile,
}: {
  models: Models | null;
  voice: VoiceStatus | null;
  disabled: boolean;
  onConfigure: (kind: Kind) => void;
  onToggleAutoCompile?: (enabled: boolean) => void;
}) {
  const { t } = useTranslation("settings");
  const autoCompile = models?.auto_compile ?? true;
  return (
    <div className="model-capabilities">
      {(Object.keys(modelNames) as Kind[]).map((kind) => {
        const binding = models?.[kind];
        const enabled = kind === "llm" ? !!binding : !!voice?.enabled;
        const status = !models
          ? t("status.readingSettings")
          : kind === "voice"
            ? !voice
              ? t("status.readingSettings")
              : voice.session?.error
                ? t("voice.status.transcriptionFailed")
                : voice.error
                  ? t("voice.status.needsCheck")
                  : t(enabled ? "status.enabled" : "status.disabled")
            : t(enabled ? "status.configured" : "status.notConfigured");
        const model =
          binding?.source === "local"
            ? "Qwen3-ASR · 0.6B"
            : binding?.source === "cli"
              ? binding.cli_agent
                ? `${cliAgentMeta[binding.cli_agent].name} · ${
                    binding.cli_model?.trim()
                      ? cliModelDisplayName(binding.cli_agent, binding.cli_model)
                      : t("capability.cliDefaultModel")
                  }`
                : t("capability.cliMode")
              : binding?.model;
        return (
          <section key={kind} className="model-capability" aria-labelledby={`model-${kind}`}>
            <div className="model-cap-icon">
              <Icon name={kind === "llm" ? "spark" : "mic"} size={21} />
            </div>
            <div className="model-cap-body">
              <h3 id={`model-${kind}`}>{t(modelNames[kind])}</h3>
              {kind === "llm" && <p className="field-help">{t("capability.assistantDescription")}</p>}
              <div className="model-cap-meta">
                {model && <span className="model-cap-name">{model}</span>}
                <span className="model-cap-status">{status}</span>
              </div>
            </div>
            <button
              className="model-text-button"
              disabled={!models || disabled}
              onClick={() => onConfigure(kind)}
              aria-label={`${t(enabled ? "actions.manage" : "actions.configure")} ${t(modelNames[kind])}`}
            >
              {t(enabled ? "actions.manage" : "actions.configure")}
              <Icon name="chevron" size={14} />
            </button>
          </section>
        );
      })}
      <section className="settings-section auto-organize-setting">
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
            disabled={!models || disabled || !native || !onToggleAutoCompile}
            onChange={(e) => onToggleAutoCompile?.(e.target.checked)}
          />
        </div>
      </section>
    </div>
  );
}
