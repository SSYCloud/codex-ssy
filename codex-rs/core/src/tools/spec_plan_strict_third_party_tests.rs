//! Strict Code Mode Only: deferral, mode overrides, and hidden/denied tools.
use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn strict_flag_does_nothing_outside_effective_code_mode_only() {
    let (_, mut turn) = make_session_and_context().await;
    set_features(&mut turn, &[Feature::CodeMode, Feature::CodeModeOnly]);
    turn.code_mode_available = true;
    update_config(&mut turn, |config| {
        config.code_mode.direct_only_tool_namespaces = vec!["client".to_string()];
        config.code_mode.excluded_tool_namespaces = vec!["client".to_string()];
    });
    for mode in [ToolMode::Direct, ToolMode::CodeMode] {
        update_turn_settings_for_test(&mut turn, |settings| {
            let model = Arc::make_mut(&mut settings.model_info);
            model.tool_mode = Some(mode);
            model.supports_search_tool = true;
        });
        let inputs = || ToolPlanInputs {
            dynamic_tools: vec![
                dynamic_tool(Some("client"), "eager", /*defer_loading*/ false),
                dynamic_tool(Some("client"), "deferred", /*defer_loading*/ true),
                dynamic_tool(
                    /*namespace*/ None,
                    "client_echo",
                    /*defer_loading*/ false,
                ),
            ],
            tool_runtimes: vec![mcp_runtime(
                "sample",
                "mcp__sample",
                "lookup",
                ToolExposure::Direct,
            )],
            ..ToolPlanInputs::default()
        };
        set_feature(
            &mut turn,
            Feature::CodeModeOnlyStrictThirdPartyTools,
            /*enabled*/ false,
        );
        let off = ToolPlanProbe::from_router(plan_with_model(&turn, turn.model_info(), inputs()));
        assert_eq!(off.tool_mode, mode);
        set_feature(
            &mut turn,
            Feature::CodeModeOnlyStrictThirdPartyTools,
            /*enabled*/ true,
        );
        let on = ToolPlanProbe::from_router(plan_with_model(&turn, turn.model_info(), inputs()));
        assert_eq!(on, off, "strict flag changed effective {mode:?}");
    }
}
