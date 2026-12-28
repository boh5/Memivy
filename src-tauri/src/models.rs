use crate::errors::HostError;
use crate::workspace::{HostResult, Workspace, require_main};
use memivy_core::{
    model::{LlmBackend, ModelConfig, cli::DetectedCli},
    models::{Binding, ModelSettings, Source},
};
use serde::Serialize;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager};

#[derive(Default)]
pub(crate) struct ModelTests(Mutex<Vec<Proof>>);

struct Proof {
    token: String,
    revision: String,
    kind: String,
    binding: String,
    at: Instant,
    candidate: Binding,
}

#[derive(Serialize)]
pub(crate) struct View {
    revision: String,
    llm: Option<BindingView>,
    voice: BindingView,
    auto_compile: bool,
}

#[derive(Serialize)]
pub(crate) struct BindingView {
    #[serde(flatten)]
    binding: Binding,
    has_key: bool,
}

impl From<Binding> for BindingView {
    fn from(mut binding: Binding) -> Self {
        let has_key = binding.api_key.take().is_some_and(|k| !k.is_empty());
        Self { binding, has_key }
    }
}

fn view(r: ModelSettings, auto_compile: bool) -> View {
    View {
        revision: r.revision,
        llm: r.llm.map(Into::into),
        voice: r.voice.into(),
        auto_compile,
    }
}

pub(crate) fn load(state: &Workspace) -> HostResult<ModelSettings> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    crate::storage::validate_config_path(&state.app_dir.join("models.json"), home.as_deref())?;
    crate::storage::validate_config_path(&state.config, home.as_deref())?;
    ModelSettings::with_legacy(&state.app_dir, &state.config).map_err(HostError::from)
}

pub(crate) fn read_llm(state: &Workspace) -> HostResult<LlmBackend> {
    if ModelSettings::exists(&state.app_dir) {
        ModelSettings::read(&state.app_dir)?
            .llm_backend()
            .map_err(HostError::from)
    } else {
        ModelConfig::read(&state.config)
            .map(LlmBackend::Api)
            .map_err(HostError::from)
    }
}

#[tauri::command]
pub(crate) async fn cli_detect(window: tauri::WebviewWindow) -> HostResult<Vec<DetectedCli>> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    Ok(memivy_core::model::cli::detect_installed_clis().await)
}

fn changed(window: &tauri::WebviewWindow) {
    let _ = window.app_handle().emit("settings-changed", ());
}

#[tauri::command]
pub(crate) fn models_load(
    window: tauri::WebviewWindow,
    state: tauri::State<Workspace>,
) -> HostResult<View> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let settings = load(&state)?;
    let auto_compile = state.store().state_db().auto_compile().unwrap_or(true);
    Ok(view(settings, auto_compile))
}

#[derive(Serialize)]
pub(crate) struct TestResult {
    token: Option<String>,
    binding: BindingView,
    message: String,
    message_params: serde_json::Value,
}

fn prepare_binding(binding: &mut Binding, previous: Option<&Binding>) {
    if binding.source == Source::Cli {
        binding.base_url.clear();
        binding.model.clear();
        binding.api_key = None;
        binding.cli_model = binding
            .cli_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        binding.cli_binary_path = binding
            .cli_binary_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if !binding
            .cli_agent
            .is_some_and(memivy_core::model::CliAgent::supports_reasoning_effort)
        {
            binding.cli_reasoning_effort = None;
        }
        return;
    }
    binding.cli_agent = None;
    binding.cli_model = None;
    binding.cli_binary_path = None;
    binding.cli_reasoning_effort = None;
    binding.base_url = binding.base_url.trim().trim_end_matches('/').to_string();
    if binding.api_key.is_none() {
        binding.api_key = previous
            .filter(|b| {
                b.source == Source::Service
                    && binding.source == Source::Service
                    && b.provider == binding.provider
                    && b.base_url.trim().trim_end_matches('/') == binding.base_url
            })
            .and_then(|b| b.api_key.clone());
    } else if binding.api_key.as_deref() == Some("") {
        binding.api_key = None;
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn models_test(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    tests: tauri::State<'_, ModelTests>,
    revision: String,
    kind: String,
    mut binding: Binding,
) -> HostResult<TestResult> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let r = load(&state)?;
    if r.revision != revision {
        return Err(HostError::new("configuration_conflict"));
    }
    let previous = match kind.as_str() {
        "llm" => r.llm.as_ref(),
        "voice" => Some(&r.voice),
        _ => return Err(HostError::new("invalid")),
    };
    prepare_binding(&mut binding, previous);
    let message_params = serde_json::json!({});
    let message = match kind.as_str() {
        "llm" if binding.source == Source::Cli => {
            let cli_cfg = binding.cli_config()?;
            let store = state.store();
            if let Some(ref p) = cli_cfg.binary_path {
                memivy_core::model::cli::validate_binary_path_with_vault(
                    std::path::Path::new(p),
                    Some(store.vault_root()),
                )
                .map_err(|_| HostError::new("cli_path_invalid"))?;
            }
            memivy_core::model::cli::probe(&cli_cfg, Some(store.vault_root()))
                .await
                .map_err(HostError::from)?;
            "model_test_cli_ready".to_string()
        }
        "llm" => {
            let m = binding.model_config()?;
            let c = memivy_core::model::tools::probe(&m)
                .await
                .map_err(HostError::from)?;
            if c.supports_agent() {
                "model_test_agent"
            } else {
                "model_test_agent_unsupported"
            }
            .to_string()
        }
        "voice" => {
            if binding.source == Source::Cli {
                return Err(HostError::new("model_configuration"));
            }
            let m = binding.model_config()?;
            crate::updates::spawn_blocking(move || {
                memivy_core::models::transcribe(&m, &vec![0.; 16000])
            })
            .await
            .map_err(|_| HostError::new("speech_test_failed"))??;
            "model_test_speech_silence".into()
        }
        _ => return Err(HostError::new("invalid")),
    };
    if load(&state)?.revision != revision {
        return Err(HostError::new("configuration_conflict"));
    }
    if kind == "llm" {
        return Ok(TestResult {
            token: None,
            binding: binding.into(),
            message,
            message_params,
        });
    }
    let token = uuid::Uuid::new_v4().to_string();
    let mut proofs = tests
        .0
        .lock()
        .map_err(|_| HostError::new("model_test_unavailable"))?;
    proofs.retain(|p| p.at.elapsed() < Duration::from_secs(600));
    if proofs.len() >= 32 {
        proofs.remove(0);
    }
    let public = BindingView::from(binding.clone());
    proofs.push(Proof {
        token: token.clone(),
        revision,
        kind,
        binding: serde_json::to_string(&public.binding)
            .map_err(|_| HostError::new("model_configuration"))?,
        at: Instant::now(),
        candidate: binding,
    });
    Ok(TestResult {
        token: Some(token),
        binding: public,
        message,
        message_params,
    })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn models_apply(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, Workspace>,
    tests: tauri::State<'_, ModelTests>,
    revision: String,
    kind: String,
    mut binding: Option<Binding>,
    token: Option<String>,
    _confirmed: Option<bool>,
    auto_compile: Option<bool>,
    clear_binding: Option<bool>,
) -> HostResult<View> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    let mut r = load(&state)?;
    if r.revision != revision {
        return Err(HostError::new("configuration_conflict"));
    }
    let previous = r.clone();
    if let Some(b) = &binding
        && b.source == Source::Service
        && kind != "llm"
    {
        let serialized = serde_json::to_string(&BindingView::from(b.clone()).binding)
            .map_err(|_| HostError::new("model_configuration"))?;
        let proofs = tests
            .0
            .lock()
            .map_err(|_| HostError::new("model_test_unavailable"))?;
        let proof = proofs.iter().find(|p| {
            Some(&p.token) == token.as_ref()
                && p.revision == revision
                && p.kind == kind
                && p.binding == serialized
                && p.at.elapsed() < Duration::from_secs(600)
        });
        let proof = proof.ok_or(HostError::new("model_test_required"))?;
        binding = Some(proof.candidate.clone());
    }
    let root = state.app_dir.clone();
    let store = state.store();
    let mut current_auto_compile = store.state_db().auto_compile().unwrap_or(true);
    match kind.as_str() {
        "llm" => {
            if binding.as_ref().is_some_and(|b| b.source == Source::Local) {
                return Err(HostError::new("model_configuration"));
            }
            if clear_binding == Some(true) || (binding.is_none() && auto_compile.is_none()) {
                r.llm = None;
                r.save(&root, &revision)?;
            } else if let Some(b) = &mut binding {
                let was_cli = r
                    .llm
                    .as_ref()
                    .is_some_and(|prev| prev.source == Source::Cli);
                prepare_binding(b, r.llm.as_ref());
                if b.source == Source::Cli {
                    let cli_cfg = b.cli_config()?;
                    if let Some(ref p) = cli_cfg.binary_path {
                        memivy_core::model::cli::validate_binary_path_with_vault(
                            std::path::Path::new(p),
                            Some(store.vault_root()),
                        )
                        .map_err(|_| HostError::new("cli_path_invalid"))?;
                    }
                } else {
                    b.model_config()?;
                }
                r.llm = Some(b.clone());
                r.save(&root, &revision)?;
                // Protect subscription quota on first switch from non-CLI to local CLI.
                if !was_cli && b.source == Source::Cli && auto_compile.is_none() {
                    store.state_db().set_auto_compile(false)?;
                    current_auto_compile = false;
                }
            }
            if let Some(flag) = auto_compile {
                store.state_db().set_auto_compile(flag)?;
                current_auto_compile = flag;
            }
        }
        "voice" => {
            if binding.as_ref().is_some_and(|b| b.source == Source::Cli) {
                return Err(HostError::new("model_configuration"));
            }
            if let Some(b) = binding {
                let next = b;
                window
                    .app_handle()
                    .state::<crate::voice::Voice>()
                    .0
                    .retain_recording_config(&mut r, &next)?;
                r.voice = next;
                r.save(&root, &revision)?;
                if let Err(e) = crate::voice::set_enabled(window.app_handle(), true).await {
                    let error = rollback_config(&root, &r, previous, e);
                    changed(&window);
                    return Err(error);
                }
            } else {
                crate::voice::set_enabled(window.app_handle(), false).await?;
            }
        }
        _ => return Err(HostError::new("invalid")),
    }
    changed(&window);
    Ok(view(r, current_auto_compile))
}

#[tauri::command]
pub(crate) async fn models_clear(window: tauri::WebviewWindow, kind: String) -> HostResult<()> {
    let _update_work = crate::updates::work()?;
    require_main(&window)?;
    if kind == "voice" {
        return crate::voice::clear_model(window.app_handle()).await;
    }
    Err(HostError::new("invalid"))
}

fn rollback_config(
    root: &std::path::Path,
    candidate: &ModelSettings,
    mut previous: ModelSettings,
    error: HostError,
) -> HostError {
    if previous.save(root, &candidate.revision).is_ok() {
        error
    } else {
        HostError::new("configuration_restore_failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_views_and_test_signatures_never_contain_credentials() {
        let private = Binding {
            source: Source::Service,
            base_url: "http://localhost:1234/v1".into(),
            model: "fixture-model".into(),
            api_key: Some("private-fixture-key".into()),
            ..Binding::default()
        };
        let response = BindingView::from(private.clone());
        let bytes = serde_json::to_string(&response).unwrap();
        assert!(!bytes.contains("private-fixture-key"));
        assert!(!bytes.contains("api_key"));
        assert!(response.has_key);
        let submitted: Binding = serde_json::from_str(&bytes).unwrap();
        assert_eq!(
            serde_json::to_string(&submitted).unwrap(),
            serde_json::to_string(&response.binding).unwrap()
        );
        let all = view(
            ModelSettings {
                llm: Some(private.clone()),
                voice: private,
                ..ModelSettings::default()
            },
            true,
        );
        let all_json = serde_json::to_string(&all).unwrap();
        assert!(!all_json.contains("private-fixture-key"));
        assert!(!all_json.contains("embedding"));
        assert!(all_json.contains(r#""auto_compile":true"#));
    }

    #[test]
    fn untested_binding_preserves_only_same_provider_endpoint_credentials() {
        let previous = Binding {
            source: Source::Service,
            base_url: "https://example.com/v1".into(),
            model: "old-model".into(),
            api_key: Some("fixture-key".into()),
            ..Binding::default()
        };
        let mut candidate = Binding {
            base_url: " https://example.com/v1/ ".into(),
            model: "new-model".into(),
            api_key: None,
            ..previous.clone()
        };
        prepare_binding(&mut candidate, Some(&previous));
        assert_eq!(candidate.api_key, previous.api_key);
        let dir = tempfile::tempdir().unwrap();
        let mut settings = ModelSettings {
            llm: Some(candidate.clone()),
            ..ModelSettings::default()
        };
        settings.save(dir.path(), "initial").unwrap();
        assert_eq!(
            ModelSettings::read(dir.path()).unwrap().llm.unwrap().model,
            "new-model"
        );
        candidate.api_key = None;
        candidate.provider = memivy_core::model::Provider::Gemini;
        prepare_binding(&mut candidate, Some(&previous));
        assert!(candidate.api_key.is_none());
        candidate.provider = previous.provider;
        candidate.base_url = "https://different.example/v1".into();
        prepare_binding(&mut candidate, Some(&previous));
        assert!(candidate.api_key.is_none());
        candidate.base_url = previous.base_url.clone();
        candidate.api_key = Some(String::new());
        prepare_binding(&mut candidate, Some(&previous));
        assert!(candidate.api_key.is_none());
    }

    #[test]
    fn activation_rollback_restores_config_but_never_overwrites_a_newer_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut previous = ModelSettings::default();
        previous.save(dir.path(), "initial").unwrap();
        let mut candidate = previous.clone();
        candidate.voice.disable_reasoning = true;
        candidate.save(dir.path(), &previous.revision).unwrap();
        assert_eq!(
            rollback_config(
                dir.path(),
                &candidate,
                previous.clone(),
                HostError::new("model_configuration")
            )
            .code,
            "model_configuration"
        );
        let mut newer = ModelSettings::read(dir.path()).unwrap();
        assert!(!newer.voice.disable_reasoning);
        assert_ne!(newer.revision, previous.revision);
        let revision = newer.revision.clone();
        newer.voice.disable_reasoning = true;
        newer.save(dir.path(), &revision).unwrap();
        assert_eq!(
            rollback_config(
                dir.path(),
                &candidate,
                previous,
                HostError::new("model_configuration")
            )
            .code,
            "configuration_restore_failed"
        );
        assert_eq!(
            ModelSettings::read(dir.path()).unwrap().revision,
            newer.revision
        );
    }
}
