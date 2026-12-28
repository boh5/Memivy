export type Kind = "llm" | "voice";
export type Provider = "openai_compatible" | "openai_responses" | "anthropic" | "gemini";
export type CliAgent = "codex" | "agy" | "claude" | "gemini";

export const CLI_AGENTS: readonly CliAgent[] = ["codex", "agy", "claude", "gemini"] as const;

export type CliAuthStatus = "authenticated" | "login_required" | "unknown";
export type CliReasoningEffort = "low" | "medium" | "high";

export type CliModelOption = {
  id: string;
  label: string;
  detail?: string | null;
};

export const cliAgentMeta: Record<
  CliAgent,
  {
    name: string;
    executable: string;
    loginCommand: string;
    modelPlaceholder: string;
    supportsEffort: boolean;
    presets: readonly CliModelOption[];
  }
> = {
  codex: {
    name: "Codex CLI",
    executable: "codex",
    loginCommand: "codex login",
    modelPlaceholder: "gpt-5.4",
    supportsEffort: true,
    presets: [
      { id: "gpt-5.4", label: "GPT-5.4", detail: "gpt-5.4" },
      { id: "gpt-5.4-mini", label: "GPT-5.4 Mini", detail: "gpt-5.4-mini" },
      { id: "gpt-5.3-codex", label: "GPT-5.3 Codex", detail: "gpt-5.3-codex" },
    ],
  },
  agy: {
    name: "Antigravity CLI (agy)",
    executable: "agy",
    loginCommand: "agy login",
    modelPlaceholder: "gemini-4-neon",
    supportsEffort: true,
    presets: [
      { id: "gemini-helium", label: "Gemini Helium", detail: "gemini-helium" },
      { id: "gemini-4-neon", label: "Gemini Neon", detail: "gemini-4-neon" },
      { id: "gemini-4-carbon", label: "Gemini Carbon", detail: "gemini-4-carbon" },
      { id: "gemini-4-hydrogen", label: "Gemini Hydrogen", detail: "gemini-4-hydrogen" },
      { id: "gemini-pro-orchestrator", label: "Orchestrator", detail: "gemini-pro-orchestrator" },
    ],
  },
  claude: {
    name: "Claude Code",
    executable: "claude",
    loginCommand: "claude",
    modelPlaceholder: "sonnet",
    supportsEffort: true,
    presets: [
      { id: "sonnet", label: "Sonnet", detail: "sonnet" },
      { id: "opus", label: "Opus", detail: "opus" },
      { id: "haiku", label: "Haiku", detail: "haiku" },
      { id: "fable", label: "Fable", detail: "fable" },
    ],
  },
  gemini: {
    name: "Gemini CLI",
    executable: "gemini",
    loginCommand: "gemini",
    modelPlaceholder: "pro",
    supportsEffort: false,
    presets: [
      { id: "auto", label: "Auto", detail: "auto" },
      { id: "pro", label: "Pro", detail: "pro" },
      { id: "flash", label: "Flash", detail: "flash" },
      { id: "flash-lite", label: "Flash Lite", detail: "flash-lite" },
    ],
  },
};

export type DetectedCli = {
  agent: CliAgent;
  name: string;
  executable: string;
  binary_path: string | null;
  version: string | null;
  login_command: string;
  auth_status?: CliAuthStatus;
  models?: CliModelOption[];
};

export function cliModelOptions(agent: CliAgent, info?: DetectedCli | null): CliModelOption[] {
  const discovered = info?.models?.filter((m) => !!m.id?.trim()) ?? [];
  return discovered.length > 0 ? discovered : [...cliAgentMeta[agent].presets];
}

export function cliModelDisplayName(agent: CliAgent, modelId: string, info?: DetectedCli | null): string {
  const trimmed = modelId.trim();
  const match =
    info?.models?.find((m) => m.id === trimmed) ??
    cliAgentMeta[agent].presets.find((m) => m.id === trimmed);
  return match?.label ?? trimmed;
}

export const providerKeys = {
  openai_compatible: "capability.providers.openaiCompatible",
  openai_responses: "capability.providers.openaiResponses",
  anthropic: "capability.providers.anthropic",
  gemini: "capability.providers.gemini",
} as const;
export const providerUrls: Record<Provider, string> = {
  openai_compatible: "https://api.openai.com/v1",
  openai_responses: "https://api.openai.com/v1",
  anthropic: "https://api.anthropic.com",
  gemini: "https://generativelanguage.googleapis.com",
};
export type Binding = {
  provider: Provider;
  source: "local" | "service" | "cli";
  base_url: string;
  has_key: boolean;
  api_key?: string | null;
  model: string;
  cli_agent?: CliAgent | null;
  cli_model?: string | null;
  cli_binary_path?: string | null;
  cli_reasoning_effort?: CliReasoningEffort | null;
  disable_reasoning: boolean;
  max_output_tokens: number | null;
  output_token_parameter: "max_tokens" | "max_completion_tokens";
};
export type Models = {
  revision: string;
  llm: Binding | null;
  voice: Binding;
  auto_compile: boolean;
};
export const emptyBinding = (): Binding => ({
  provider: "openai_compatible",
  source: "local",
  base_url: "",
  has_key: false,
  model: "",
  cli_agent: null,
  cli_model: null,
  cli_binary_path: null,
  cli_reasoning_effort: null,
  disable_reasoning: false,
  max_output_tokens: null,
  output_token_parameter: "max_tokens",
});
// Keep these module-level values as translation keys. Resolving them here would
// freeze the first language for consumers that import this module once.
type ModelNameKey = "model.names.llm" | "model.names.voice";
export const modelNames = {
  llm: "model.names.llm",
  voice: "model.names.voice",
} as const satisfies Record<Kind, ModelNameKey>;
