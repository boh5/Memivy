//! Safe IPC errors: never serialize third-party diagnostics or credentials.
use memivy_core::{model::ProbeError, vault::VaultError, wiki_agent::AgentFailure};
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HostError {
    pub code: &'static str,
}

impl HostError {
    pub const fn new(code: &'static str) -> Self {
        Self { code }
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code)
    }
}

impl std::error::Error for HostError {}

impl From<VaultError> for HostError {
    fn from(value: VaultError) -> Self {
        Self::new(match value {
            VaultError::McpDisabled => "mcp_disabled",
            VaultError::Io => "io",
            VaultError::PermissionDenied => "vault_permission_denied",
            VaultError::Database => "database",
            VaultError::Busy => "busy",
            VaultError::Invalid => "invalid",
            VaultError::InvalidVaultPath | VaultError::NonEmptyNonVaultDir => "vault_invalid_path",
            VaultError::Unavailable => "unavailable",
            VaultError::Conflict | VaultError::CompiledRawRequiresConfirmation => "conflict",
            VaultError::RequestConflict => "request_conflict",
            VaultError::CloudFileUnavailable => "cloud_file_unavailable",
            VaultError::Schema => "schema",
            VaultError::Integrity | VaultError::ZipSlip => "integrity",
            VaultError::DestinationExists => "destination_exists",
            VaultError::SearchBudget => "search_budget",
            VaultError::CollectionName => "collection_name",
            VaultError::NavigationLimit => "navigation_limit",
        })
    }
}

impl From<AgentFailure> for HostError {
    fn from(value: AgentFailure) -> Self {
        Self::new(match value {
            AgentFailure::Network => "model_network",
            AgentFailure::Authentication => "model_authentication",
            AgentFailure::RateLimit => "model_rate_limit",
            AgentFailure::InvalidAnswer => "discussion_invalid_answer",
            AgentFailure::SourceUnavailable => "discussion_source_unavailable",
            AgentFailure::ToolsUnsupported => "model_tools_unsupported",
            AgentFailure::Budget => "agent_budget",
            AgentFailure::Conflict => "conflict",
            AgentFailure::CloudFileUnavailable => "cloud_file_unavailable",
            AgentFailure::CliNotFound => "cli_not_found",
            AgentFailure::CliAuthRequired => "cli_auth_required",
            AgentFailure::CliSecurityViolation => "cli_security_violation",
            AgentFailure::Cancelled => "cancelled",
        })
    }
}

impl From<ProbeError> for HostError {
    fn from(value: ProbeError) -> Self {
        Self::new(match value {
            ProbeError::Configuration => "model_configuration",
            ProbeError::Endpoint => "model_endpoint",
            ProbeError::Network => "model_network",
            ProbeError::Status(401 | 403) => "model_authentication",
            ProbeError::Status(429) => "model_rate_limit",
            ProbeError::Status(_) => "model_status",
            ProbeError::TooLarge => "model_too_large",
            ProbeError::InvalidResponse => "model_invalid_response",
            ProbeError::Truncated => "model_truncated",
            ProbeError::ToolsUnsupported => "model_tools_unsupported",
            ProbeError::CliNotFound => "cli_not_found",
            ProbeError::CliAuthRequired => "cli_auth_required",
            ProbeError::CliSecurityViolation => "cli_security_violation",
            ProbeError::Cancelled => "cancelled",
        })
    }
}

pub const KNOWN_CODES: &[&str] = &[
    "agent_budget",
    "agent_model_required",
    "app_path_unavailable",
    "audio_conversion_failed",
    "audio_interrupted",
    "busy",
    "cancelled",
    "capture_mode_invalid",
    "capture_origin_invalid",
    "capture_source_required",
    "capture_window_required",
    "capture_window_unavailable",
    "cli_auth_required",
    "cli_not_found",
    "cli_path_invalid",
    "cli_security_violation",
    "cloud_file_unavailable",
    "collection_name",
    "configuration_conflict",
    "configuration_restore_failed",
    "conflict",
    "context_export_budget",
    "context_export_clipboard",
    "context_export_unavailable",
    "context_limit",
    "database",
    "desktop_dialog_active",
    "desktop_menu_failed",
    "desktop_model_required",
    "desktop_settings_confirm_failed",
    "desktop_settings_invalid",
    "desktop_settings_save_failed",
    "desktop_settings_unreadable",
    "desktop_status_failed",
    "destination_exists",
    "discussion_interrupted",
    "discussion_invalid_answer",
    "discussion_source_unavailable",
    "discussion_unavailable",
    "display_unavailable",
    "draft_conflict",
    "file_dialog_failed",
    "forbidden",
    "general_reset_partial",
    "import_busy",
    "import_file_binary",
    "import_file_empty",
    "import_file_encoding",
    "import_file_limit",
    "import_file_name",
    "import_file_read",
    "import_file_size",
    "import_file_type",
    "import_selection_changed",
    "import_total_size",
    "integration_failed",
    "integrity",
    "invalid",
    "invalid_language",
    "io",
    "language_preferences_unavailable",
    "language_save_failed",
    "login_status_failed",
    "login_update_failed",
    "main_dialog_active",
    "main_window_required",
    "main_window_unavailable",
    "mcp_clipboard",
    "mcp_diagnostic_failed",
    "mcp_disabled",
    "mcp_invalid_response",
    "mcp_missing",
    "mcp_protocol_failed",
    "mcp_settings_failed",
    "mcp_start_failed",
    "mcp_timeout",
    "mcp_tools_mismatch",
    "mcp_version_mismatch",
    "microphone_format",
    "microphone_missing",
    "microphone_permission",
    "microphone_start_timeout",
    "microphone_unavailable",
    "model_authentication",
    "model_cache_io",
    "model_cache_mismatch",
    "model_cache_path",
    "model_configuration",
    "model_configuration_invalid",
    "model_configuration_lock",
    "model_configuration_path",
    "model_configuration_read",
    "model_configuration_save",
    "model_configuration_too_large",
    "model_connection_invalid",
    "model_connection_limit",
    "model_connection_missing",
    "model_delete_failed",
    "model_download_incomplete",
    "model_download_network",
    "model_download_paused",
    "model_download_range",
    "model_download_size",
    "model_endpoint",
    "model_input_invalid",
    "model_invalid_response",
    "model_local_binding",
    "model_network",
    "model_rate_limit",
    "model_required",
    "model_status",
    "model_test_agent",
    "model_test_agent_unsupported",
    "model_test_basic",
    "model_test_cli_ready",
    "model_test_enhanced",
    "model_test_failed",
    "model_test_required",
    "model_test_speech_silence",
    "model_test_unavailable",
    "model_too_large",
    "model_tools_unsupported",
    "model_truncated",
    "native_menu_unavailable",
    "native_required",
    "navigation_limit",
    "operation_failed",
    "question_model_required",
    "quit_dialog_active",
    "quit_draft_unconfirmed",
    "request_conflict",
    "restore_busy",
    "restore_completed",
    "restore_failed_preserved",
    "restore_rolled_back",
    "review_unsaved",
    "save_unconfirmed",
    "schema",
    "search_budget",
    "shortcut_invalid",
    "shortcut_modifiers_required",
    "shortcut_register_failed",
    "shortcut_remove_failed",
    "shortcut_reserved",
    "shortcut_taken",
    "source_attribution",
    "speech_test_failed",
    "unavailable",
    "update_busy",
    "update_check_failed",
    "update_download_failed",
    "update_install_failed",
    "update_mcp_busy",
    "update_preferences_save_failed",
    "update_preferences_unavailable",
    "update_unavailable",
    "vault_invalid_path",
    "vault_permission_denied",
    "voice_action_invalid",
    "voice_audio_invalid",
    "voice_audio_save_failed",
    "voice_audio_unreadable",
    "voice_busy",
    "voice_cache_unavailable",
    "voice_cleanup_failed",
    "voice_component_missing",
    "voice_configuration_invalid",
    "voice_connection_lost",
    "voice_directory_invalid",
    "voice_disabled",
    "voice_download_failed",
    "voice_download_required",
    "voice_draft_conflict",
    "voice_draft_exists",
    "voice_endpoint_changed",
    "voice_incomplete",
    "voice_initialization_failed",
    "voice_interrupted",
    "voice_local",
    "voice_no_audio",
    "voice_no_transcription",
    "voice_not_loaded",
    "voice_pipe_unavailable",
    "voice_recording_active",
    "voice_request_invalid",
    "voice_response_invalid",
    "voice_service_failed",
    "voice_session_ended",
    "voice_settings_invalid",
    "voice_settings_unreadable",
    "voice_shortcut_failed",
    "voice_target_invalid",
    "voice_timeout",
    "voice_transcription_failed",
    "window_draft_preserved",
    "window_drag_failed",
    "window_drag_invalid",
    "window_geometry_failed",
    "window_hide_failed",
    "window_not_ready",
    "window_operation_failed",
    "window_position_save_failed",
    "window_size_invalid",
];

// Map string errors from native subsystems to known error codes.
// Never inspect translated text to infer an error type.
impl From<String> for HostError {
    fn from(value: String) -> Self {
        Self::from(value.as_str())
    }
}

impl From<&str> for HostError {
    fn from(value: &str) -> Self {
        Self::new(
            KNOWN_CODES
                .iter()
                .copied()
                .find(|code| *code == value)
                .unwrap_or("operation_failed"),
        )
    }
}

impl From<HostError> for String {
    fn from(value: HostError) -> Self {
        value.code.to_owned()
    }
}

impl From<memivy_core::models::Error> for HostError {
    fn from(value: memivy_core::models::Error) -> Self {
        Self::new(value.code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn known_codes_match_both_error_locales_100_percent() {
        let en: serde_json::Value =
            serde_json::from_str(include_str!("../../locales/en/errors.json")).unwrap();
        let zh: serde_json::Value =
            serde_json::from_str(include_str!("../../locales/zh-CN/errors.json")).unwrap();
        let en_keys: BTreeSet<&str> = en.as_object().unwrap().keys().map(String::as_str).collect();
        let zh_keys: BTreeSet<&str> = zh.as_object().unwrap().keys().map(String::as_str).collect();
        let known_set: BTreeSet<&str> = KNOWN_CODES.iter().copied().collect();
        assert_eq!(en_keys, zh_keys);
        assert_eq!(known_set, en_keys);
        for code in KNOWN_CODES {
            assert!(
                en.get(code)
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| !v.trim().is_empty()),
                "{code}"
            );
            assert!(
                zh.get(code)
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| !v.trim().is_empty()),
                "{code}"
            );
            assert_eq!(HostError::from(*code).code, *code);
        }
        assert_eq!(
            HostError::from(zh["conflict"].as_str().unwrap()).code,
            "operation_failed"
        );
    }

    #[test]
    fn preserves_vault_and_probe_errors_and_redacts_unknown() {
        assert_eq!(HostError::from(VaultError::Conflict).code, "conflict");
        assert_eq!(
            HostError::from(VaultError::PermissionDenied).code,
            "vault_permission_denied"
        );
        assert_eq!(
            HostError::from(VaultError::InvalidVaultPath).code,
            "vault_invalid_path"
        );
        assert_eq!(
            HostError::from(VaultError::CloudFileUnavailable).code,
            "cloud_file_unavailable"
        );
        assert_eq!(
            HostError::from(ProbeError::Status(429)).code,
            "model_rate_limit"
        );
        assert_eq!(
            serde_json::to_string(&HostError::from("secret api key".to_owned())).unwrap(),
            r#"{"code":"operation_failed"}"#
        );
    }
}
