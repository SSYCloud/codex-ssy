//! Shared App fixtures for app submodule unit tests.
//!
//! This module keeps heavyweight `App` construction and config-inspection helpers available to
//! focused sibling test modules without making `app/tests.rs` the only practical place to test
//! app-owned behavior.
//! Return the large fixture on the heap so async scenarios do not embed it in their stack frames.

use super::*;
use codex_models_manager::test_support::construct_model_info_offline_for_tests;
use codex_models_manager::test_support::get_model_offline_for_tests;

pub(crate) use super::cloud_switch_wait::ClipboardHandoff;
pub(crate) use super::cloud_switch_wait::wait_for_cloud_switch;

/// Opt in to testing the original Command Center modal through the chat widget.
pub(super) fn use_modal_agents_overview(app: &mut App) {
    app.config
        .features
        .disable(Feature::TuiWorkspace)
        .expect("disable TUI workspace for the modal fixture");
    app.cli_kv_overrides
        .push(("features.tui_workspace".to_owned(), false.into()));
}

pub(super) fn enable_side_retention(app: &mut App) -> Result<()> {
    app.config.features.enable(Feature::TuiWorkspace)?;
    app.local_settings.transcript_mode = crate::transcript_mode::TranscriptMode::Owned;
    app.keymap = crate::keymap::RuntimeKeymap::for_session(
        &app.local_settings.tui.keymap,
        app.local_settings.workspace_enabled(&app.config),
    )
    .map_err(color_eyre::eyre::Report::msg)?;
    Ok(())
}

fn test_session_telemetry(config: &Config, model: &str) -> SessionTelemetry {
    let model_info =
        construct_model_info_offline_for_tests(model, &config.to_models_manager_config());
    SessionTelemetry::new(
        ThreadId::new(),
        model,
        model_info.slug.as_str(),
        /*account_id*/ None,
        /*account_email*/ None,
        /*auth_mode*/ None,
        "test_originator".to_string(),
        /*log_user_prompts*/ false,
        "test".to_string(),
        serde_json::from_value(serde_json::json!("cli"))
            .expect("cli session source should deserialize"),
    )
}

pub(super) fn app_enabled_in_effective_config(config: &Config, app_id: &str) -> Option<bool> {
    config
        .config_layer_stack
        .effective_config()
        .as_table()
        .and_then(|table| table.get("apps"))
        .and_then(TomlValue::as_table)
        .and_then(|apps| apps.get(app_id))
        .and_then(TomlValue::as_table)
        .and_then(|app| app.get("enabled"))
        .and_then(TomlValue::as_bool)
}
