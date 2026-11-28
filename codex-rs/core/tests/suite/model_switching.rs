use anyhow::Result;
use codex_config::types::Personality;
use codex_core::CodexThread;
use codex_core::ForkSnapshot;
use codex_core::TurnInputRequest;
use codex_login::CodexAuth;
use codex_models_manager::bundled_models_response;
use codex_models_manager::manager::RefreshStrategy;
use codex_prompts::render_model_instructions;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::Settings;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ConfigShellToolType;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelServiceTier;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::openai_models::TruncationPolicyConfig;
use codex_protocol::openai_models::default_input_modalities;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_image_generation_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_models_once;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_completed;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::local_requests;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use test_case::test_case;
use wiremock::MockServer;

fn read_only_user_turn(test: &TestCodex, items: Vec<UserInput>, model: String) -> TurnInputRequest {
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::read_only(), test.cwd_path());
    TurnInputRequest::user_input(items).with_thread_settings(ThreadSettingsOverrides {
        environments: Some(local_requests(test.config.cwd.clone())),
        approval_policy: Some(AskForApproval::Never),
        sandbox_policy: Some(sandbox_policy),
        permission_profile,
        collaboration_mode: Some(CollaborationMode {
            mode: ModeKind::Default,
            settings: Settings {
                model,
                reasoning_effort: test.config.model_reasoning_effort.clone(),
                developer_instructions: None,
            },
        }),
        ..Default::default()
    })
}

async fn submit_model_turn(
    thread: &CodexThread,
    model: &str,
    mut thread_settings: ThreadSettingsOverrides,
) -> Result<()> {
    thread_settings.model = Some(model.to_string());
    thread
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "switch models".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(thread_settings),
        )
        .await?;
    wait_for_event(thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    Ok(())
}

fn test_model_info(
    slug: &str,
    display_name: &str,
    description: &str,
    input_modalities: Vec<InputModality>,
) -> ModelInfo {
    ModelInfo {
        slug: slug.to_string(),
        display_name: display_name.to_string(),
        description: Some(description.to_string()),
        default_reasoning_level: Some(ReasoningEffort::Medium),
        supported_reasoning_levels: vec![ReasoningEffortPreset {
            effort: ReasoningEffort::Medium,
            description: ReasoningEffort::Medium.to_string(),
        }],
        shell_type: ConfigShellToolType::UnifiedExec,
        visibility: ModelVisibility::List,
        supported_in_api: true,
        input_modalities,
        supports_search_tool: false,
        supports_experimental_context: false,
        use_responses_lite: false,
        supports_reasoning_effort_updates: false,
        guardian: None,
        node_repl_auto_review_required: false,
        node_repl_disabled: false,
        auto_review_model_override: None,
        model_specialty: None,
        tool_mode: None,
        multi_agent_version: None,
        multi_agent_reasoning_effort: None,
        multi_agent_tools_in_code_mode: None,
        priority: 1,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        available_access_programs: None,
        upgrade: None,
        model_messages: None,
        include_skills_usage_instructions: false,
        include_plugin_usage_instructions: false,
        include_apps_usage_instructions: false,
        supports_reasoning_summary_parameter: true,
        default_reasoning_summary: ReasoningSummary::Auto,
        support_verbosity: false,
        default_verbosity: None,
        availability_nux: None,
        apply_patch_tool_type: None,
        web_search_tool_type: Default::default(),
        truncation_policy: TruncationPolicyConfig::bytes(/*limit*/ 10_000),
        supports_image_detail_original: false,
        context_window: Some(272_000),
        max_context_window: None,
        auto_compact_token_limit: None,
        comp_hash: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: Vec::new(),
    }
}

fn configure_model_switching_fixture(model: &mut ModelInfo) {
    // Exercise model selection and history without changing the request transport,
    // starting Code Mode, or compacting the mocked history on a model switch.
    model.tool_mode = None;
    model.multi_agent_version = None;
    model.use_responses_lite = false;
    model.comp_hash = None;
}

#[test_case(None; "model only")]
#[test_case(Some(Personality::Pragmatic); "model and personality")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_turn_model_change_appends_model_instructions_developer_message(
    personality: Option<Personality>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = MockServer::start().await;
    let resp_mock = mount_sse_once(&server, sse_completed("resp-1")).await;

    let mut builder =
        test_codex().with_model_info_override("gpt-5.6-terra", configure_model_switching_fixture);
    let test = builder.build_with_auto_env(&server).await?;
    let next_model = "gpt-5.5";

    submit_model_turn(
        &test.codex,
        next_model,
        ThreadSettingsOverrides {
            personality,
            ..Default::default()
        },
    )
    .await?;

    let request = resp_mock.single_request();
    assert_eq!(request.body_json()["model"], next_model);
    let developer_texts = request.message_input_texts("developer");
    let expected_model = bundled_models_response()?
        .models
        .into_iter()
        .find(|model| model.slug == next_model)
        .expect("expected target model in bundled catalog");
    let expected_instructions = render_model_instructions(&expected_model);
    assert!(
        developer_texts.iter().any(|text| {
            text.contains("<model_switch>") && text.contains(&expected_instructions)
        })
    );
    assert!(
        developer_texts
            .iter()
            .all(|text| !text.contains("<personality_spec>")),
        "model switch should not emit a personality update"
    );

    Ok(())
}

#[test_case(None, "gpt-5.6-terra"; "model-generated base instructions and original model")]
#[test_case(None, "gpt-5.5"; "model-generated base instructions and fork model")]
#[test_case(Some("inherited custom base instructions"), "gpt-5.6-terra"; "custom base instructions and original model")]
#[test_case(Some("inherited custom base instructions"), "gpt-5.5"; "custom base instructions and fork model")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_turn_after_empty_prefix_fork_preserves_inherited_base_instructions(
    custom_base_instructions: Option<&'static str>,
    turn_model: &'static str,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = MockServer::start().await;
    let resp_mock = mount_sse_once(&server, sse_completed("resp-fork")).await;

    let initial_model = "gpt-5.6-terra";
    let mut builder = test_codex()
        .with_model_info_override(initial_model, configure_model_switching_fixture)
        .with_config(move |config| {
            config.base_instructions = custom_base_instructions.map(str::to_string);
        });
    let test = builder.build_with_auto_env(&server).await?;
    test.codex.ensure_rollout_materialized().await;
    test.codex.flush_rollout().await?;
    let source_rollout_path = test.codex.rollout_path().expect("rollout path");
    let source_history =
        codex_rollout::RolloutRecorder::get_rollout_history(&source_rollout_path).await?;
    let expected_provenance = match custom_base_instructions {
        Some(_) => BaseInstructionsProvenance::Custom,
        None => BaseInstructionsProvenance::Model {
            model: initial_model.to_string(),
        },
    };
    assert_eq!(
        source_history
            .get_base_instructions()
            .and_then(|instructions| instructions.provenance),
        Some(expected_provenance)
    );

    let mut fork_config = test.config.clone();
    fork_config.model = Some("gpt-5.5".to_string());
    fork_config.base_instructions = None;
    let fork = test
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::TruncateBeforeNthUserMessage(0),
            codex_core::StartThreadOptions::new(fork_config),
            source_rollout_path,
        )
        .await?;
    submit_model_turn(&fork.thread, turn_model, ThreadSettingsOverrides::default()).await?;

    let request = resp_mock.single_request();
    assert_eq!(request.body_json()["model"], turn_model);
    if let Some(instructions) = custom_base_instructions {
        assert_eq!(request.instructions_text(), instructions);
    }
    let model_switch_count = request
        .message_input_texts("developer")
        .iter()
        .filter(|text| text.contains("<model_switch>"))
        .count();
    assert_eq!(
        model_switch_count,
        usize::from(custom_base_instructions.is_none() && turn_model != initial_model),
        "only inherited model-generated instructions should change models"
    );

    Ok(())
}

#[test_case(None; "omitted personality keeps opt-out")]
#[test_case(Some(Personality::Friendly); "friendly clears opt-out")]
#[test_case(Some(Personality::Pragmatic); "pragmatic clears opt-out")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_change_respects_personality_opt_out_updates(
    personality: Option<Personality>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let resp_mock = mount_sse_sequence(
        &server,
        vec![sse_completed("resp-1"), sse_completed("resp-2")],
    )
    .await;

    let next_model = "exp-codex-personality";
    let mut builder = test_codex()
        .with_model_info_override(next_model, |model| {
            configure_model_switching_fixture(model);
            model
                .model_messages
                .as_mut()
                .expect("test model should have instruction metadata")
                .instructions_template = Some(
                "Catalog instructions.\n# Personality\nCatalog style.\n# Rules\nKeep the rules."
                    .to_string(),
            );
        })
        .with_model("gpt-5.5")
        .with_config(|config| config.personality = Some(Personality::None));
    let test = builder.build_with_auto_env(&server).await?;

    submit_model_turn(
        &test.codex,
        &test.session_configured.model,
        ThreadSettingsOverrides::default(),
    )
    .await?;

    core_test_support::submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            personality,
            ..Default::default()
        },
    )
    .await?;

    submit_model_turn(&test.codex, next_model, ThreadSettingsOverrides::default()).await?;

    let requests = resp_mock.requests();
    assert_eq!(requests.len(), 2, "expected two model requests");

    let second_request = requests.last().expect("expected second request");
    let developer_texts = second_request.message_input_texts("developer");
    let model_switch = developer_texts
        .iter()
        .find(|text| text.contains("<model_switch>"))
        .expect("expected model switch message when model changes");
    let expected_instructions = if personality.is_some() {
        "Catalog instructions.\n# Personality\nCatalog style.\n# Rules\nKeep the rules."
    } else {
        "Catalog instructions.\n# Rules\nKeep the rules."
    };
    assert!(model_switch.contains(expected_instructions));
    assert!(
        !developer_texts
            .iter()
            .any(|text| text.contains("<personality_spec>")),
        "did not expect personality update message when model changed in same turn"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_tier_change_is_applied_on_next_http_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let resp_mock = mount_sse_sequence(
        &server,
        vec![sse_completed("resp-1"), sse_completed("resp-2")],
    )
    .await;

    let test = test_codex().build(&server).await?;

    test.submit_turn_with_service_tier("fast turn", Some(ServiceTier::Fast.request_value()))
        .await?;
    test.submit_turn_with_service_tier("standard turn", /*service_tier*/ None)
        .await?;

    let requests = resp_mock.requests();
    assert_eq!(requests.len(), 2, "expected two model requests");

    let first_body = requests[0].body_json();
    let second_body = requests[1].body_json();

    assert_eq!(first_body["service_tier"].as_str(), Some("priority"));
    assert_eq!(second_body.get("service_tier"), None);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flex_service_tier_is_applied_to_http_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let model_slug = "test-flex-model";
    let mut flex_model = test_model_info(
        model_slug,
        model_slug,
        "supports flex tier",
        default_input_modalities(),
    );
    flex_model.service_tiers = vec![ModelServiceTier {
        id: ServiceTier::Flex.request_value().to_string(),
        name: "flex".to_string(),
        description: "Flexible processing.".to_string(),
    }];
    let resp_mock = mount_sse_once(&server, sse_completed("resp-1")).await;

    let mut builder = test_codex()
        .with_model(model_slug)
        .with_config(move |config| {
            config.model_catalog = Some(ModelsResponse {
                models: vec![flex_model],
            });
        });
    let test = builder.build(&server).await?;

    test.submit_turn_with_service_tier("flex turn", Some(ServiceTier::Flex.request_value()))
        .await?;

    let request = resp_mock.single_request();
    let body = request.body_json();
    assert_eq!(body["service_tier"].as_str(), Some("flex"));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_service_tier_is_omitted_from_http_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let model_slug = "test-no-tier-model";
    let model = test_model_info(
        model_slug,
        model_slug,
        "no service tiers",
        default_input_modalities(),
    );
    let resp_mock = mount_sse_once(&server, sse_completed("resp-1")).await;

    let mut builder = test_codex()
        .with_model(model_slug)
        .with_config(move |config| {
            config.model_catalog = Some(ModelsResponse {
                models: vec![model],
            });
        });
    let test = builder.build(&server).await?;

    test.submit_turn_with_service_tier("fast turn", Some(ServiceTier::Fast.request_value()))
        .await?;

    let request = resp_mock.single_request();
    let body = request.body_json();
    assert_eq!(body.get("service_tier"), None);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_configured_service_tier_warns_at_session_start() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let model_slug = "test-no-tier-model";
    let model = test_model_info(
        model_slug,
        model_slug,
        "no service tiers",
        default_input_modalities(),
    );
    let mut builder = test_codex()
        .with_model(model_slug)
        .with_config(move |config| {
            config.service_tier = Some(ServiceTier::Fast.request_value().to_string());
            config.model_catalog = Some(ModelsResponse {
                models: vec![model],
            });
        });
    let test = builder.build(&server).await?;

    let warning = wait_for_event(&test.codex, |event| {
        matches!(
            event,
            EventMsg::Warning(warning)
                if warning.message.contains("will be omitted from requests")
        )
    })
    .await;
    let EventMsg::Warning(warning) = warning else {
        unreachable!("wait_for_event matched a warning")
    };
    assert_eq!(
        warning.message,
        "Configured service tier `priority` is not advertised as supported for model `test-no-tier-model` and will be omitted from requests."
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_service_tier_override_is_omitted_from_http_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let model_slug = "test-default-tier-model";
    let mut model = test_model_info(
        model_slug,
        model_slug,
        "has catalog default service tier",
        default_input_modalities(),
    );
    model.service_tiers = vec![ModelServiceTier {
        id: ServiceTier::Fast.request_value().to_string(),
        name: "fast".to_string(),
        description: "Fast processing.".to_string(),
    }];
    model.default_service_tier = Some(ServiceTier::Fast.request_value().to_string());
    let resp_mock = mount_sse_once(&server, sse_completed("resp-1")).await;

    let mut builder = test_codex()
        .with_model(model_slug)
        .with_config(move |config| {
            config.model_catalog = Some(ModelsResponse {
                models: vec![model],
            });
        });
    let test = builder.build(&server).await?;

    test.submit_turn_with_service_tier("default turn", Some(SERVICE_TIER_DEFAULT_REQUEST_VALUE))
        .await?;

    let request = resp_mock.single_request();
    let body = request.body_json();
    assert_eq!(body.get("service_tier"), None);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn null_service_tier_override_is_omitted_from_http_turn_with_catalog_default() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let model_slug = "test-null-default-tier-model";
    let mut model = test_model_info(
        model_slug,
        model_slug,
        "has catalog default service tier",
        default_input_modalities(),
    );
    model.service_tiers = vec![ModelServiceTier {
        id: ServiceTier::Fast.request_value().to_string(),
        name: "fast".to_string(),
        description: "Fast processing.".to_string(),
    }];
    model.default_service_tier = Some(ServiceTier::Fast.request_value().to_string());
    let resp_mock = mount_sse_once(&server, sse_completed("resp-1")).await;

    let mut builder = test_codex()
        .with_model(model_slug)
        .with_config(move |config| {
            config.model_catalog = Some(ModelsResponse {
                models: vec![model],
            });
        });
    let test = builder.build(&server).await?;

    test.submit_turn_with_service_tier("standard turn", /*service_tier*/ None)
        .await?;

    let request = resp_mock.single_request();
    let body = request.body_json();
    assert_eq!(body.get("service_tier"), None);

    Ok(())
}

#[derive(Clone, Copy)]
enum MediaHistorySource {
    Live,
    Resume,
    Fork,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generated_image_is_replayed_for_image_capable_models() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = MockServer::start().await;
    let image_model_slug = "test-image-model";
    let image_model = test_model_info(
        image_model_slug,
        "Test Image Model",
        "supports image input",
        default_input_modalities(),
    );
    mount_models_once(
        &server,
        ModelsResponse {
            models: vec![image_model],
        },
    )
    .await;

    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-1"),
                ev_image_generation_call("ig_123", "completed", "lobster", "Zm9v"),
                ev_completed_with_tokens("resp-1", /*total_tokens*/ 10),
            ]),
            sse_completed("resp-2"),
        ],
    )
    .await;

    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            config.model = Some(image_model_slug.to_string());
        });
    let test = builder.build(&server).await?;
    let models_manager = test.thread_manager.get_models_manager();
    let _ = models_manager
        .list_models(
            RefreshStrategy::OnlineIfUncached,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;

    test.codex
        .start_or_steer_turn(read_only_user_turn(
            &test,
            vec![UserInput::Text {
                text: "generate a lobster".to_string(),
                text_elements: Vec::new(),
            }],
            image_model_slug.to_string(),
        ))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    test.codex
        .start_or_steer_turn(read_only_user_turn(
            &test,
            vec![UserInput::Text {
                text: "describe the generated image".to_string(),
                text_elements: Vec::new(),
            }],
            image_model_slug.to_string(),
        ))
        .await?;
    wait_for_event(&test.codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;

    let requests = responses.requests();
    assert_eq!(requests.len(), 2, "expected two model requests");

    let second_request = requests.last().expect("expected second request");
    let image_generation_calls = second_request.inputs_of_type("image_generation_call");
    assert_eq!(
        image_generation_calls.len(),
        1,
        "expected generated image history to be replayed as an image_generation_call"
    );
    assert_eq!(
        image_generation_calls[0]["result"].as_str(),
        Some("Zm9v"),
        "expected the original generated image payload to be preserved"
    );
    Ok(())
}
