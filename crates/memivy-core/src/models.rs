//! Per-capability model settings (LLM and Voice). Secrets never enter the vault or database.
use crate::{
    fs_util::{lock, write_json},
    model::{
        CliAgent, CliConfig, CliReasoningEffort, LlmBackend, ModelConfig, OutputTokenParameter,
    },
};
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, os::unix::fs::PermissionsExt, path::Path, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    ConfigurationRead,
    ConfigurationInvalid,
    ConfigurationSave,
    ConfigurationLock,
    Conflict,
    ConfigurationTooLarge,
    LocalBinding,
    ModelRequired,
    Endpoint,
    Network,
    Authentication,
    RateLimit,
    HttpStatus,
    ResponseTooLarge,
    InvalidResponse,
    InputInvalid,
    AudioInvalid,
    CliNotFound,
    CliAuthRequired,
    CliSecurityViolation,
    CliPathInvalid,
}

impl Error {
    pub const fn code(self) -> &'static str {
        match self {
            Self::ConfigurationRead => "model_configuration_read",
            Self::ConfigurationInvalid => "model_configuration_invalid",
            Self::ConfigurationSave => "model_configuration_save",
            Self::ConfigurationLock => "model_configuration_lock",
            Self::Conflict => "configuration_conflict",
            Self::ConfigurationTooLarge => "model_configuration_too_large",
            Self::LocalBinding => "model_local_binding",
            Self::ModelRequired => "model_required",
            Self::Endpoint => "model_endpoint",
            Self::Network => "model_network",
            Self::Authentication => "model_authentication",
            Self::RateLimit => "model_rate_limit",
            Self::HttpStatus => "model_status",
            Self::ResponseTooLarge => "model_too_large",
            Self::InvalidResponse => "model_invalid_response",
            Self::InputInvalid => "model_input_invalid",
            Self::AudioInvalid => "voice_audio_invalid",
            Self::CliNotFound => "cli_not_found",
            Self::CliAuthRequired => "cli_auth_required",
            Self::CliSecurityViolation => "cli_security_violation",
            Self::CliPathInvalid => "cli_path_invalid",
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for Error {}

impl From<Error> for String {
    fn from(value: Error) -> Self {
        value.code().into()
    }
}

impl From<crate::model::ProbeError> for Error {
    fn from(value: crate::model::ProbeError) -> Self {
        use crate::model::ProbeError;
        match value {
            ProbeError::Configuration => Self::ConfigurationInvalid,
            ProbeError::Endpoint => Self::Endpoint,
            ProbeError::Network => Self::Network,
            ProbeError::Status(401 | 403) => Self::Authentication,
            ProbeError::Status(429) => Self::RateLimit,
            ProbeError::Status(_) => Self::HttpStatus,
            ProbeError::TooLarge => Self::ResponseTooLarge,
            ProbeError::InvalidResponse | ProbeError::Truncated | ProbeError::ToolsUnsupported => {
                Self::InvalidResponse
            }
            ProbeError::CliNotFound => Self::CliNotFound,
            ProbeError::CliAuthRequired => Self::CliAuthRequired,
            ProbeError::CliSecurityViolation => Self::CliSecurityViolation,
            ProbeError::Cancelled => Self::Network,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
const FILE: &str = "models.json";

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    #[default]
    Local,
    Service,
    Cli,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Binding {
    pub provider: crate::model::Provider,
    pub source: Source,
    pub base_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    pub model: String,
    pub disable_reasoning: bool,
    pub max_output_tokens: Option<u32>,
    pub output_token_parameter: OutputTokenParameter,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_agent: Option<CliAgent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_reasoning_effort: Option<CliReasoningEffort>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelSettings {
    pub revision: String,
    pub format_version: u32,
    pub retained_voice: Option<RetainedVoice>,
    pub llm: Option<Binding>,
    pub voice: Binding,
}

impl Default for ModelSettings {
    fn default() -> Self {
        Self {
            revision: "initial".into(),
            format_version: 2,
            retained_voice: None,
            llm: None,
            voice: Binding::default(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RetainedVoice {
    pub session_id: String,
    pub config: ModelConfig,
}

impl Binding {
    pub fn model_config(&self) -> Result<ModelConfig> {
        if self.source != Source::Service {
            return Err(Error::LocalBinding);
        }
        let model = ModelConfig {
            provider: self.provider,
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            disable_reasoning: self.disable_reasoning,
            max_output_tokens: self.max_output_tokens,
            output_token_parameter: self.output_token_parameter,
        };
        model.endpoint().map_err(Error::from)?;
        Ok(model)
    }

    pub fn cli_config(&self) -> Result<CliConfig> {
        if self.source != Source::Cli {
            return Err(Error::ConfigurationInvalid);
        }
        let agent = self.cli_agent.ok_or(Error::ConfigurationInvalid)?;
        let model = self
            .cli_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(m) = &model
            && !crate::model::cli::is_valid_cli_model_name(m)
        {
            return Err(Error::InputInvalid);
        }
        let binary_path = self
            .cli_binary_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        // Syntactic validation only so moving/upgrading a saved binary never locks out Settings.
        // Live filesystem checks run in models_test, models_apply (new candidate), and cli::resolve_binary.
        if let Some(p) = &binary_path {
            let path = Path::new(p);
            if !path.is_absolute()
                || p.len() > 4096
                || p.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
            {
                return Err(Error::CliPathInvalid);
            }
        }
        let reasoning_effort = if agent.supports_reasoning_effort() {
            self.cli_reasoning_effort
        } else {
            None
        };
        Ok(CliConfig {
            agent,
            binary_path,
            model,
            reasoning_effort,
        })
    }

    pub fn llm_backend(&self) -> Result<LlmBackend> {
        match self.source {
            Source::Service => Ok(LlmBackend::Api(self.model_config()?)),
            Source::Cli => Ok(LlmBackend::Cli(self.cli_config()?)),
            Source::Local => Err(Error::LocalBinding),
        }
    }
}

impl ModelSettings {
    pub fn exists(root: &Path) -> bool {
        root.join(FILE).exists()
    }

    pub fn read(root: &Path) -> Result<Self> {
        let (settings, migration) = Self::read_file(root)?;
        if migration != Some(true) {
            return Ok(settings);
        }
        let _lock = lock(root, "models.lock").map_err(|_| Error::ConfigurationLock)?;
        let (settings, migration) = Self::read_file(root)?;
        if migration == Some(true) {
            write_json(&root.join(FILE), &settings).map_err(|_| Error::ConfigurationSave)?;
        }
        Ok(settings)
    }

    fn read_file(root: &Path) -> Result<(Self, Option<bool>)> {
        let p = root.join(FILE);
        if !p.exists() {
            return Ok((Self::default(), None));
        }
        let m = fs::symlink_metadata(&p).map_err(|_| Error::ConfigurationRead)?;
        if !m.is_file() || m.permissions().mode() & 0o777 != 0o600 || m.len() > 256 * 1024 {
            return Err(Error::ConfigurationInvalid);
        }
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(p).map_err(|_| Error::ConfigurationRead)?)
                .map_err(|_| Error::ConfigurationInvalid)?;
        let migration = if value.get("connections").is_some() {
            Some(import_connections(root, &mut value)?)
        } else {
            if value["format_version"] != 2 {
                return Err(Error::ConfigurationInvalid);
            }
            None
        };
        let settings: Self =
            serde_json::from_value(value).map_err(|_| Error::ConfigurationInvalid)?;
        settings.validate()?;
        Ok((settings, migration))
    }

    pub fn with_legacy(root: &Path, legacy: &Path) -> Result<Self> {
        let mut r = Self::read(root)?;
        if !Self::exists(root) && legacy.exists() {
            let m = ModelConfig::read(legacy).map_err(Error::from)?;
            r.llm = Some(Binding {
                provider: m.provider,
                source: Source::Service,
                base_url: m.base_url,
                api_key: m.api_key,
                model: m.model,
                disable_reasoning: m.disable_reasoning,
                max_output_tokens: m.max_output_tokens,
                output_token_parameter: m.output_token_parameter,
                cli_agent: None,
                cli_model: None,
                cli_binary_path: None,
                cli_reasoning_effort: None,
            });
        }
        Ok(r)
    }

    pub fn save(&mut self, root: &Path, expected: &str) -> Result<()> {
        let _lock = lock(root, "models.lock").map_err(|_| Error::ConfigurationLock)?;
        let (current, migration) = Self::read_file(root)?;
        if migration == Some(false) {
            return Err(Error::ConfigurationInvalid);
        }
        if current.revision != expected {
            return Err(Error::Conflict);
        }
        self.validate()?;
        if serde_json::to_vec(self)
            .map_err(|_| Error::ConfigurationSave)?
            .len()
            > 250 * 1024
        {
            return Err(Error::ConfigurationTooLarge);
        }
        self.revision = uuid::Uuid::new_v4().to_string();
        let bytes = serde_json::to_vec(self).map_err(|_| Error::ConfigurationSave)?;
        crate::fs_util::write_atomic(&root.join(FILE), &bytes, Some(0o600))
            .map_err(|_| Error::ConfigurationSave)
    }

    pub fn llm_config(&self) -> Result<ModelConfig> {
        self.llm
            .as_ref()
            .ok_or(Error::ModelRequired)?
            .model_config()
    }

    pub fn llm_backend(&self) -> Result<LlmBackend> {
        self.llm.as_ref().ok_or(Error::ModelRequired)?.llm_backend()
    }

    fn validate(&self) -> Result<()> {
        if let Some(llm) = &self.llm {
            match llm.source {
                Source::Service => {
                    llm.model_config()?;
                }
                Source::Cli => {
                    if llm.api_key.as_ref().is_some_and(|k| !k.is_empty())
                        || !llm.base_url.trim().is_empty()
                    {
                        return Err(Error::ConfigurationInvalid);
                    }
                    llm.cli_config()?;
                }
                Source::Local => return Err(Error::LocalBinding),
            }
        }
        match self.voice.source {
            Source::Local => {}
            Source::Service => {
                self.voice.model_config()?;
            }
            Source::Cli => return Err(Error::ConfigurationInvalid),
        }
        if let Some(retained) = &self.retained_voice {
            retained.config.endpoint().map_err(Error::from)?;
        }
        Ok(())
    }

    pub fn voice_config(
        &self,
        session_id: &str,
        endpoint: &str,
        model: &str,
    ) -> Result<ModelConfig> {
        if let Some(retained) = &self.retained_voice
            && retained.session_id == session_id
            && retained.config.base_url == endpoint
            && retained.config.model == model
        {
            return Ok(retained.config.clone());
        }
        let active = self.voice.model_config()?;
        if active.base_url != endpoint || active.model != model {
            return Err(Error::ConfigurationInvalid);
        }
        Ok(active)
    }
}

/// Import old connection references at the file boundary before voice can rewrite its
/// snapshot. Unreadable optional voice state keeps the old file intact while
/// active model reads remain available; settings writes must wait for recovery.
fn import_connections(root: &Path, value: &mut serde_json::Value) -> Result<bool> {
    use serde_json::{Value, json};
    let connections = value["connections"]
        .as_array()
        .ok_or(Error::ConfigurationInvalid)?
        .clone();
    let flatten = |binding: &mut Value| -> Result<()> {
        if binding.is_null() {
            return Ok(());
        }
        if binding["source"] == "service" {
            let id = binding["connection"]
                .as_str()
                .ok_or(Error::ConfigurationInvalid)?;
            let mut matches = connections.iter().filter(|c| c["id"].as_str() == Some(id));
            let connection = matches.next().ok_or(Error::ConfigurationInvalid)?;
            if matches.next().is_some() {
                return Err(Error::ConfigurationInvalid);
            }
            binding["base_url"] = connection["base_url"].clone();
            binding["api_key"] = connection["api_key"].clone();
        }
        binding
            .as_object_mut()
            .ok_or(Error::ConfigurationInvalid)?
            .remove("connection");
        Ok(())
    };
    for kind in ["llm", "voice"] {
        flatten(&mut value[kind])?;
    }
    if let Some(obj) = value.as_object_mut() {
        obj.remove("embedding");
    }
    let voice_import = (|| -> Result<()> {
        let bytes = match fs::read(root.join("voice/session.json")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(Error::ConfigurationRead),
        };
        let mut session: Value =
            serde_json::from_slice(&bytes).map_err(|_| Error::ConfigurationInvalid)?;
        if session["binding"]["source"] == "service" {
            let config = if session["binding"].get("connection").is_some() {
                flatten(&mut session["binding"])?;
                serde_json::from_value::<Binding>(session["binding"].clone())
                    .map_err(|_| Error::ConfigurationInvalid)?
                    .model_config()?
            } else {
                let active: Binding = serde_json::from_value(value["voice"].clone())
                    .map_err(|_| Error::ConfigurationInvalid)?;
                if session["binding"]["model"].as_str() != Some(active.model.as_str()) {
                    return Err(Error::ConfigurationInvalid);
                }
                active.model_config()?
            };
            if session["endpoint"].as_str() != Some(config.base_url.as_str()) {
                return Err(Error::ConfigurationInvalid);
            }
            value["retained_voice"] = json!(RetainedVoice {
                session_id: session["id"]
                    .as_str()
                    .ok_or(Error::ConfigurationInvalid)?
                    .into(),
                config,
            });
        }
        Ok(())
    })();
    value
        .as_object_mut()
        .ok_or(Error::ConfigurationInvalid)?
        .remove("connections");
    value["format_version"] = json!(2);
    Ok(voice_import.is_ok())
}

/// Shared bounded HTTP transport. Call only from blocking worker threads.
fn client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(5).min(timeout))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| Error::Network)
}

fn endpoint(m: &ModelConfig, path: &str) -> Result<String> {
    m.endpoint().map_err(Error::from)?;
    Ok(format!("{}/{}", m.base_url.trim_end_matches('/'), path))
}

fn response(r: reqwest::blocking::Response, limit: usize) -> Result<serde_json::Value> {
    if !r.status().is_success() {
        return Err(match r.status().as_u16() {
            401 | 403 => Error::Authentication,
            429 => Error::RateLimit,
            _ => Error::HttpStatus,
        });
    }
    let mut bytes = Vec::new();
    r.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Network)?;
    if bytes.len() > limit {
        return Err(Error::ResponseTooLarge);
    }
    serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)
}

pub fn transcribe(m: &ModelConfig, samples: &[f32]) -> Result<String> {
    if samples.is_empty() || samples.len() > 16000 * 20 || samples.iter().any(|n| !n.is_finite()) {
        return Err(Error::AudioInvalid);
    }
    let pcm: Vec<u8> = samples
        .iter()
        .flat_map(|s| ((s.clamp(-1., 1.) * 32767.) as i16).to_le_bytes())
        .collect();
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + pcm.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(16000u32.to_le_bytes());
    wav.extend(32000u32.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend((pcm.len() as u32).to_le_bytes());
    wav.extend(pcm);
    let form = reqwest::blocking::multipart::Form::new()
        .text("model", m.model.clone())
        .text("response_format", "json")
        .part(
            "file",
            reqwest::blocking::multipart::Part::bytes(wav)
                .file_name("segment.wav")
                .mime_str("audio/wav")
                .map_err(|_| Error::AudioInvalid)?,
        );
    let mut req = client(Duration::from_secs(60))?
        .post(endpoint(m, "audio/transcriptions")?)
        .multipart(form);
    if let Some(key) = &m.api_key {
        req = req.bearer_auth(key)
    }
    let v = response(req.send().map_err(|_| Error::Network)?, 64 * 1024)?;
    v["text"]
        .as_str()
        .filter(|t| t.len() <= 32000)
        .map(str::to_owned)
        .ok_or(Error::InvalidResponse)
}
