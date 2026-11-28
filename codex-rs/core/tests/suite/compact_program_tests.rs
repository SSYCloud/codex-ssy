//! Model-switch compaction must retain the historical model/program pair across replay.

use super::*;
use codex_core::CodexThread;
use codex_core::TurnStartOptions;
use codex_protocol::turn_input::CyberAccessProgram;
use pretty_assertions::assert_eq;
use test_case::test_case;
use wiremock::ResponseTemplate;

#[derive(Clone, Copy, Debug)]
enum History {
    Live,
    Resume,
    Fork,
    Rollback,
    IncompleteRollback,
    ApiKeyResume,
    ApiKeyEnabledResume,
    ApiKeyCustomProviderResume,
}

#[derive(Clone, Copy, Debug)]
enum Compaction {
    RemoteHash,
    RemoteDownshift,
    LocalHash,
    LocalDownshift,
    Fallback,
}

async fn submit_pair(
    thread: &CodexThread,
    model: &str,
    program: Option<CyberAccessProgram>,
) -> Result<()> {
    thread
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: format!("turn with {model}"),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                model: Some(model.to_owned()),
                ..Default::default()
            })
            .on_start(TurnStartOptions {
                cyber_access_program: program,
                ..Default::default()
            }),
        )
        .await?;
    let event = wait_for_event(thread, |event| {
        matches!(event, EventMsg::TurnComplete(_) | EventMsg::Error(_))
    })
    .await;
    if let EventMsg::Error(error) = event {
        anyhow::bail!("turn failed: {error:?}");
    }
    Ok(())
}

#[test_case("next-model", Some(CyberAccessProgram::Standard); "standard after model switch")]
#[test_case("gpt-5.5", None; "omitted after same model hash change")]
#[test_case("next-model", Some(CyberAccessProgram::DaybreakBlue); "explicit blue remains denied")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_key_resume_compaction_retries_current_program(
    current_model: &str,
    current_program: Option<CyberAccessProgram>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let previous_model = "gpt-5.5";
    let mut previous =
        model_info_with_context_window(previous_model, /*context_window*/ 273_000);
    previous.comp_hash = Some("previous-hash".to_owned());
    let mut current = previous.clone();
    current.slug = current_model.to_owned();
    current.comp_hash = Some("current-hash".to_owned());
    let initial_models = ModelsResponse {
        models: vec![previous.clone()],
    };
    let mut provider = openai_model_provider(&server);
    provider.stream_max_retries = Some(0);
    let mut builder = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_model(previous_model)
        .with_config(move |config| {
            config.model_catalog = Some(initial_models.clone());
            config.model_provider = provider;
        });
    let initial = builder.build_with_auto_env(&server).await?;
    mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("history", "previous history"),
            ev_completed_with_tokens("history", /*total_tokens*/ 100),
        ]),
    )
    .await;
    submit_pair(
        &initial.codex,
        previous_model,
        Some(CyberAccessProgram::DaybreakBlue),
    )
    .await?;
    initial.codex.shutdown_and_wait().await?;
    server.reset().await;

    // The resumed API key lacks Blue access, including when Blue is explicitly requested again.
    let denied = ResponseTemplate::new(/*s*/ 403).set_body_json(json!({"error": {
        "message": "API key is not entitled to daybreak_blue"
    }}));
    let mut replies = vec![denied.clone()];
    if current_program == Some(CyberAccessProgram::DaybreakBlue) {
        replies.push(denied);
    } else {
        replies.push(sse_response(sse(vec![
            json!({"type": "response.output_item.done", "item": {
                "type": "compaction", "encrypted_content": "AUTHORIZED_SUMMARY"
            }}),
            ev_completed_with_tokens("compact", /*total_tokens*/ 10),
        ])));
        replies.push(sse_response(sse(vec![ev_completed("current")])));
    }
    let requests = mount_response_sequence(&server, replies).await;
    let models = if current_model == previous_model {
        vec![current]
    } else {
        vec![previous, current]
    };
    let provider = initial.config.model_provider.clone();
    builder = builder
        .with_auth(CodexAuth::from_api_key("test-key"))
        .with_config(move |config| {
            config.model_catalog = Some(ModelsResponse { models });
            config.model_provider = provider;
            config
                .features
                .enable(Feature::ApiKeyModelDiscovery)
                .expect("enable API-key model discovery");
            config
                .features
                .enable(Feature::ApiKeyCyberAccessPrograms)
                .expect("enable API-key Cyber access programs");
        });
    let resumed = builder
        .resume(
            &server,
            Arc::clone(&initial.home),
            initial.codex.rollout_path().expect("rollout"),
        )
        .await?;
    let result = submit_pair(&resumed.codex, current_model, current_program).await;
    resumed.codex.shutdown_and_wait().await?;
    let requests = requests.requests();
    for request in &requests {
        assert_eq!(
            request.header("authorization").as_deref(),
            Some("Bearer test-key")
        );
    }
    let requests = requests
        .iter()
        .map(|request| {
            let body = request.body_json();
            json!([body["model"], body["access_programs"]])
        })
        .collect::<Vec<_>>();
    let program = current_program
        .map(|program| json!({"cyber": program}))
        .unwrap_or(Value::Null);
    let mut expected = vec![
        json!([previous_model, {"cyber": "daybreak_blue"}]),
        json!([current_model, program]),
    ];
    if current_program == Some(CyberAccessProgram::DaybreakBlue) {
        assert!(result.is_err(), "explicit Blue unexpectedly succeeded");
    } else {
        assert!(result.is_ok(), "{result:?}; requests: {requests:?}");
        expected.push(json!([current_model, program]));
    }
    assert_eq!(requests, expected);
    Ok(())
}
