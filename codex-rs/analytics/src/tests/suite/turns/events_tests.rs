//! Turn lifecycle, prerequisites, counts, image preparation, and event payload tests.

use crate::events::TrackEventRequest;
use crate::facts::AnalyticsFact;
use crate::facts::CustomAnalyticsFact;
use crate::facts::ImageDetailSetting;
use crate::facts::ImagePreparationFact;
use crate::facts::ImagePreparationMetadata;
use crate::facts::TurnCodexErrorFact;
use crate::facts::TurnResolvedConfigFact;
use crate::reducer::AnalyticsReducer;
use crate::tests::support::ingest_turn_prerequisites;
use crate::tests::support::sample_turn_completed_notification;
use crate::tests::support::sample_turn_resolved_config;
use codex_app_server_protocol::TurnStatus as AppServerTurnStatus;
use codex_protocol::error::CodexErr;
use codex_protocol::error::UsageLimitReachedError;
use pretty_assertions::assert_eq;
use serde_json::json;

#[tokio::test]
async fn image_preparation_fact_is_included_in_turn_event() {
    let mut reducer = AnalyticsReducer::default();
    let mut events = Vec::new();
    ingest_turn_prerequisites(
        &mut reducer,
        &mut events,
        /*include_initialize*/ true,
        /*include_resolved_config*/ true,
        /*include_started*/ true,
        /*include_token_usage*/ false,
    )
    .await;

    let metadata = ImagePreparationMetadata {
        message_role: None,
        item_id: Some("call-1".to_string()),
        effective_detail: ImageDetailSetting::High,
        source_width: 2_048,
        source_height: 2_048,
        prepared_width: 1_600,
        prepared_height: 1_600,
    };
    reducer
        .ingest(
            AnalyticsFact::Custom(CustomAnalyticsFact::ImagePreparation(Box::new(
                ImagePreparationFact {
                    turn_id: "turn-2".to_string(),
                    metadata: metadata.clone(),
                },
            ))),
            &mut events,
        )
        .await;
    reducer
        .ingest(
            AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                "thread-2",
                "turn-2",
                AppServerTurnStatus::Completed,
                /*codex_error_info*/ None,
            ))),
            &mut events,
        )
        .await;

    let [TrackEventRequest::TurnEvent(event)] = events.as_slice() else {
        panic!("expected one turn event");
    };
    assert_eq!(event.event_params.image_preparations, vec![metadata]);
}

#[tokio::test]
async fn turn_event_preserves_first_received_plugin_inventory() {
    for plugin_ids in [
        None,
        Some(vec![]),
        Some(vec!["initial@marketplace".to_string()]),
    ] {
        let mut reducer = AnalyticsReducer::default();
        let mut out = Vec::new();
        ingest_turn_prerequisites(
            &mut reducer,
            &mut out,
            /*include_initialize*/ true,
            /*include_resolved_config*/ false,
            /*include_started*/ true,
            /*include_token_usage*/ false,
        )
        .await;

        let config = TurnResolvedConfigFact {
            active_plugin_ids_at_turn_start: plugin_ids.clone(),
            ..sample_turn_resolved_config("thread-2", "turn-2")
        };
        let later_config = TurnResolvedConfigFact {
            active_plugin_ids_at_turn_start: Some(vec!["later@marketplace".to_string()]),
            is_first_turn: false,
            ..config.clone()
        };
        for fact in [
            AnalyticsFact::Custom(CustomAnalyticsFact::TurnResolvedConfig(Box::new(config))),
            AnalyticsFact::Custom(CustomAnalyticsFact::TurnResolvedConfig(Box::new(
                later_config,
            ))),
            AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                "thread-2",
                "turn-2",
                AppServerTurnStatus::Completed,
                /*codex_error_info*/ None,
            ))),
        ] {
            reducer.ingest(fact, &mut out).await;
        }

        let [TrackEventRequest::TurnEvent(event)] = out.as_slice() else {
            panic!("expected one turn event");
        };
        assert_eq!(
            (
                &event.event_params.active_plugin_ids_at_turn_start,
                event.event_params.is_first_turn,
            ),
            (&plugin_ids, false),
        );
    }
}

#[tokio::test]
async fn turn_lifecycle_emits_turn_event() {
    let mut reducer = AnalyticsReducer::default();
    let mut out = Vec::new();

    ingest_turn_prerequisites(
        &mut reducer,
        &mut out,
        /*include_initialize*/ true,
        /*include_resolved_config*/ true,
        /*include_started*/ true,
        /*include_token_usage*/ true,
    )
    .await;
    reducer
        .ingest(
            AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                "thread-2",
                "turn-2",
                AppServerTurnStatus::Completed,
                /*codex_error_info*/ None,
            ))),
            &mut out,
        )
        .await;

    assert_eq!(out.len(), 1);
    let payload = serde_json::to_value(&out[0]).expect("serialize turn event");
    assert_eq!(payload["event_type"], json!("codex_turn_event"));
    assert_eq!(payload["event_params"]["thread_id"], json!("thread-2"));
    assert_eq!(
        payload["event_params"]["session_id"],
        json!("session-thread-2")
    );
    assert_eq!(payload["event_params"]["turn_id"], json!("turn-2"));
    assert_eq!(
        (
            payload["event_params"].get("turn_trigger"),
            payload["event_params"].get("codex_turn_source"),
        ),
        (
            Some(&serde_json::Value::Null),
            Some(&serde_json::Value::Null)
        )
    );
    assert_eq!(
        payload["event_params"]["app_server_client"],
        json!({
            "product_client_id": "codex-tui",
            "client_name": "codex-tui",
            "client_version": "1.0.0",
            "rpc_transport": "stdio",
            "experimental_api_enabled": null,
        })
    );
    assert_eq!(
        payload["event_params"]["runtime"],
        json!({
            "codex_rs_version": "0.1.0",
            "runtime_os": "macos",
            "runtime_os_version": "15.3.1",
            "runtime_arch": "aarch64",
        })
    );
    assert!(payload["event_params"].get("product_client_id").is_none());
    assert_eq!(payload["event_params"]["guardian_v2_enabled"], json!(false));
    assert_eq!(payload["event_params"]["ephemeral"], json!(false));
    assert_eq!(payload["event_params"]["workspace_kind"], json!(null));
    assert_eq!(payload["event_params"]["num_input_images"], json!(1));
    assert_eq!(payload["event_params"]["status"], json!("completed"));
    assert_eq!(payload["event_params"]["steer_count"], json!(0));
    assert_eq!(payload["event_params"]["total_tool_call_count"], json!(0));
    assert_eq!(payload["event_params"]["shell_command_count"], json!(0));
    assert_eq!(payload["event_params"]["file_change_count"], json!(0));
    assert_eq!(payload["event_params"]["mcp_tool_call_count"], json!(0));
    assert_eq!(payload["event_params"]["dynamic_tool_call_count"], json!(0));
    assert_eq!(
        payload["event_params"]["subagent_tool_call_count"],
        json!(0)
    );
    assert_eq!(payload["event_params"]["web_search_count"], json!(0));
    assert_eq!(payload["event_params"]["image_generation_count"], json!(0));
    assert_eq!(payload["event_params"]["started_at"], json!(455));
    assert_eq!(payload["event_params"]["completed_at"], json!(456));
    assert_eq!(payload["event_params"]["duration_ms"], json!(1234));
    assert_eq!(payload["event_params"]["input_tokens"], json!(123));
    assert_eq!(payload["event_params"]["cached_input_tokens"], json!(45));
    assert_eq!(
        payload["event_params"]["cache_write_input_tokens"],
        json!(7)
    );
    assert_eq!(payload["event_params"]["output_tokens"], json!(140));
    assert_eq!(
        payload["event_params"]["reasoning_output_tokens"],
        json!(13)
    );
    assert_eq!(payload["event_params"]["total_tokens"], json!(321));
}

#[tokio::test]
async fn turn_does_not_emit_without_required_prerequisites() {
    let mut reducer = AnalyticsReducer::default();
    let mut out = Vec::new();

    ingest_turn_prerequisites(
        &mut reducer,
        &mut out,
        /*include_initialize*/ false,
        /*include_resolved_config*/ true,
        /*include_started*/ false,
        /*include_token_usage*/ false,
    )
    .await;
    reducer
        .ingest(
            AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                "thread-2",
                "turn-2",
                AppServerTurnStatus::Completed,
                /*codex_error_info*/ None,
            ))),
            &mut out,
        )
        .await;
    assert!(out.is_empty());

    let mut reducer = AnalyticsReducer::default();
    let mut out = Vec::new();

    ingest_turn_prerequisites(
        &mut reducer,
        &mut out,
        /*include_initialize*/ true,
        /*include_resolved_config*/ false,
        /*include_started*/ false,
        /*include_token_usage*/ false,
    )
    .await;
    reducer
        .ingest(
            AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                "thread-2",
                "turn-2",
                AppServerTurnStatus::Completed,
                /*codex_error_info*/ None,
            ))),
            &mut out,
        )
        .await;
    assert!(out.is_empty());
}

#[tokio::test]
async fn turn_lifecycle_emits_dictation_from_accepted_inputs() {
    for (inputs, expected) in [
        (&[Some(false)][..], Some(false)),
        (&[Some(false), None][..], None),
        (&[None, Some(true), Some(false)][..], Some(true)),
    ] {
        let mut reducer = AnalyticsReducer::default();
        let mut out = Vec::new();
        ingest_turn_prerequisites(
            &mut reducer,
            &mut out,
            /*include_initialize*/ true,
            /*include_resolved_config*/ true,
            /*include_started*/ true,
            /*include_token_usage*/ false,
        )
        .await;
        for &used_dictation in inputs {
            reducer
                .ingest(
                    AnalyticsFact::Custom(CustomAnalyticsFact::AcceptedUserInput {
                        turn_id: "turn-2".to_string(),
                        used_dictation,
                    }),
                    &mut out,
                )
                .await;
        }
        reducer
            .ingest(
                AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                    "thread-2",
                    "turn-2",
                    AppServerTurnStatus::Completed,
                    /*codex_error_info*/ None,
                ))),
                &mut out,
            )
            .await;
        let [event] = out.as_slice() else {
            panic!("expected one turn event");
        };
        let payload = serde_json::to_value(event).expect("serialize turn event");
        assert_eq!(payload["event_params"]["used_dictation"], json!(expected));
    }
}

#[tokio::test]
async fn turn_lifecycle_emits_failed_turn_event() {
    let mut reducer = AnalyticsReducer::default();
    let mut out = Vec::new();

    ingest_turn_prerequisites(
        &mut reducer,
        &mut out,
        /*include_initialize*/ true,
        /*include_resolved_config*/ true,
        /*include_started*/ true,
        /*include_token_usage*/ false,
    )
    .await;
    reducer
        .ingest(
            AnalyticsFact::Custom(CustomAnalyticsFact::TurnCodexError(Box::new(
                TurnCodexErrorFact::from_codex_err(
                    "thread-2".to_string(),
                    "turn-2".to_string(),
                    &CodexErr::InvalidRequest("unknown turn environment id `env-2`".to_string()),
                ),
            ))),
            &mut out,
        )
        .await;
    reducer
        .ingest(
            AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                "thread-2",
                "turn-2",
                AppServerTurnStatus::Failed,
                Some(codex_app_server_protocol::CodexErrorInfo::BadRequest),
            ))),
            &mut out,
        )
        .await;

    assert_eq!(out.len(), 1);
    let payload = serde_json::to_value(&out[0]).expect("serialize turn event");
    assert_eq!(payload["event_params"]["status"], json!("failed"));
    assert_eq!(payload["event_params"]["turn_error"], json!("badRequest"));
    assert_eq!(
        payload["event_params"]["codex_error_kind"],
        json!("invalid_request")
    );
    assert_eq!(
        payload["event_params"]["codex_error_http_status_code"],
        json!(null)
    );
    assert_eq!(
        payload["event_params"]["usage_limit_window_minutes"],
        json!(null)
    );
}

#[tokio::test]
async fn turn_event_reports_decisive_usage_limit_window() {
    let usage_limit = |limit_window_minutes| {
        CodexErr::UsageLimitReached(UsageLimitReachedError {
            plan_type: None,
            resets_at: None,
            rate_limits: None,
            promo_message: None,
            rate_limit_reached_type: None,
            limit_window_minutes,
        })
    };
    let cases = [
        (
            usage_limit(Some(300)),
            codex_app_server_protocol::CodexErrorInfo::UsageLimitExceeded,
            json!(["usageLimitExceeded", "usage_limit_reached", 300]),
        ),
        (
            usage_limit(Some(10_080)),
            codex_app_server_protocol::CodexErrorInfo::UsageLimitExceeded,
            json!(["usageLimitExceeded", "usage_limit_reached", 10080]),
        ),
        (
            usage_limit(None),
            codex_app_server_protocol::CodexErrorInfo::UsageLimitExceeded,
            json!(["usageLimitExceeded", "usage_limit_reached", null]),
        ),
        (
            CodexErr::InvalidRequest("invalid request".to_string()),
            codex_app_server_protocol::CodexErrorInfo::BadRequest,
            json!(["badRequest", "invalid_request", null]),
        ),
    ];

    for (error, error_info, expected) in cases {
        let mut reducer = AnalyticsReducer::default();
        let mut out = Vec::new();
        ingest_turn_prerequisites(
            &mut reducer,
            &mut out,
            /*include_initialize*/ true,
            /*include_resolved_config*/ true,
            /*include_started*/ true,
            /*include_token_usage*/ false,
        )
        .await;
        reducer
            .ingest(
                AnalyticsFact::Custom(CustomAnalyticsFact::TurnCodexError(Box::new(
                    TurnCodexErrorFact::from_codex_err(
                        "thread-2".to_string(),
                        "turn-2".to_string(),
                        &error,
                    ),
                ))),
                &mut out,
            )
            .await;
        reducer
            .ingest(
                AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                    "thread-2",
                    "turn-2",
                    AppServerTurnStatus::Failed,
                    Some(error_info),
                ))),
                &mut out,
            )
            .await;

        let [event] = out.as_slice() else {
            panic!("expected one turn event");
        };
        let payload = serde_json::to_value(event).expect("serialize turn event");
        let params = &payload["event_params"];
        assert_eq!(
            json!([
                params["turn_error"],
                params["codex_error_kind"],
                params["usage_limit_window_minutes"],
            ]),
            expected
        );
    }
}

#[tokio::test]
async fn turn_completed_without_started_notification_emits_null_started_at() {
    let mut reducer = AnalyticsReducer::default();
    let mut out = Vec::new();

    ingest_turn_prerequisites(
        &mut reducer,
        &mut out,
        /*include_initialize*/ true,
        /*include_resolved_config*/ true,
        /*include_started*/ false,
        /*include_token_usage*/ false,
    )
    .await;
    reducer
        .ingest(
            AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                "thread-2",
                "turn-2",
                AppServerTurnStatus::Completed,
                /*codex_error_info*/ None,
            ))),
            &mut out,
        )
        .await;

    let payload = serde_json::to_value(&out[0]).expect("serialize turn event");
    assert_eq!(payload["event_params"]["started_at"], json!(null));
    assert_eq!(payload["event_params"]["duration_ms"], json!(1234));
    assert_eq!(payload["event_params"]["input_tokens"], json!(null));
    assert_eq!(payload["event_params"]["cached_input_tokens"], json!(null));
    assert_eq!(payload["event_params"]["output_tokens"], json!(null));
    assert_eq!(
        payload["event_params"]["reasoning_output_tokens"],
        json!(null)
    );
    assert_eq!(payload["event_params"]["total_tokens"], json!(null));
}

#[tokio::test]
async fn critical_path_payload_preserves_capture_status_and_emits_once() {
    use crate::IncompleteReason;
    use crate::TurnCriticalPath;
    use crate::TurnCriticalPathDurations;
    use crate::TurnProfileFact;
    use crate::tests::support::sample_turn_profile;

    for status in [
        AppServerTurnStatus::Completed,
        AppServerTurnStatus::Interrupted,
    ] {
        for (critical_path, expected, expected_reasons) in [
            (
                TurnCriticalPath::Disabled,
                json!([
                    "disabled", null, null, null, null, null, null, null, null, null
                ]),
                None,
            ),
            (
                TurnCriticalPath::Incomplete(vec![
                    IncompleteReason::CodeModeUnsupported,
                    IncompleteReason::UnattributedUserWait,
                ]),
                json!([
                    "incomplete",
                    null,
                    null,
                    null,
                    null,
                    null,
                    null,
                    null,
                    null,
                    null
                ]),
                Some(json!(["code_mode_unsupported", "unattributed_user_wait"])),
            ),
            (
                TurnCriticalPath::Complete(TurnCriticalPathDurations {
                    duration_ms: 1234,
                    inference_ms: 700,
                    sampling_ms: 500,
                    compaction_ms: 200,
                    auto_review_ms: 200,
                    auto_review_overhead_ms: Some(40),
                    user_wait_ms: 100,
                    tools_ms: 150,
                    overhead_ms: 80,
                    unknown_ms: 4,
                }),
                json!(["complete", 1234, 700, 500, 200, 200, 100, 150, 80, 4]),
                None,
            ),
            (
                TurnCriticalPath::Complete(TurnCriticalPathDurations {
                    duration_ms: 1234,
                    inference_ms: 1234,
                    sampling_ms: 1234,
                    compaction_ms: 0,
                    auto_review_ms: 0,
                    auto_review_overhead_ms: Some(0),
                    user_wait_ms: 0,
                    tools_ms: 0,
                    overhead_ms: 0,
                    unknown_ms: 0,
                }),
                json!(["complete", 1234, 1234, 1234, 0, 0, 0, 0, 0, 0]),
                None,
            ),
        ] {
            let mut reducer = AnalyticsReducer::default();
            let mut out = Vec::new();
            ingest_turn_prerequisites(
                &mut reducer,
                &mut out,
                /*include_initialize*/ true,
                /*include_resolved_config*/ true,
                /*include_started*/ true,
                /*include_token_usage*/ true,
            )
            .await;
            let mut profile = sample_turn_profile();
            let expected_review_overhead = match &critical_path {
                TurnCriticalPath::Complete(value) => value.auto_review_overhead_ms,
                _ => None,
            };
            profile.critical_path = critical_path;
            reducer
                .ingest(
                    AnalyticsFact::Custom(CustomAnalyticsFact::TurnProfile(Box::new(
                        TurnProfileFact {
                            turn_id: "turn-2".into(),
                            profile,
                        },
                    ))),
                    &mut out,
                )
                .await;
            for _ in 0..2 {
                reducer
                    .ingest(
                        AnalyticsFact::Notification(Box::new(sample_turn_completed_notification(
                            "thread-2",
                            "turn-2",
                            status.clone(),
                            /*codex_error_info*/ None,
                        ))),
                        &mut out,
                    )
                    .await;
            }
            assert_eq!(out.len(), 1);
            let payload = serde_json::to_value(&out[0]).unwrap();
            let params = &payload["event_params"];
            assert_eq!(
                json!([
                    params["critical_path_status"],
                    params["critical_path_duration_ms"],
                    params["critical_path_inference_ms"],
                    params["critical_path_sampling_ms"],
                    params["critical_path_compaction_ms"],
                    params["critical_path_auto_review_ms"],
                    params["critical_path_user_wait_ms"],
                    params["critical_path_tools_ms"],
                    params["critical_path_overhead_ms"],
                    params["critical_path_unknown_ms"],
                ]),
                expected
            );
            assert_eq!(
                params.get("critical_path_incomplete_reasons"),
                expected_reasons.as_ref()
            );
            assert_eq!(
                params.get("critical_path_auto_review_overhead_ms"),
                Some(&json!(expected_review_overhead))
            );
            assert_eq!(params["tool_blocking_ms"], json!(250));
            assert_eq!(params["duration_ms"], json!(1234));
        }
    }
}
