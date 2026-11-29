use codex_protocol::protocol::TurnEnvironmentRequest;
use codex_protocol::protocol::TurnEnvironmentRequests;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Result;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_exec_server::LOCAL_ENVIRONMENT_ID;
use codex_extension_api::ContextualUserFragment;
use codex_extension_api::ExtensionData;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionMetrics;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::TurnInputContext;
use codex_extension_api::TurnInputContributor;
use codex_features::Feature;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::EnvironmentConfigState;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use codex_skills_extension::SkillsExtensionConfig;
use codex_skills_extension::install;
use codex_utils_path_uri::PathUri;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::context_snapshot::SnapshotEntry;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::sync::Notify;

const PRETURN_CONTEXT_DIFF_CWD: &str = "PRETURN_CONTEXT_DIFF_CWD";

enum TestTurnInputContributor {
    RecordEnvironments(Arc<Mutex<Vec<RecordedTurnInputEnvironment>>>),
    Block(Arc<Notify>),
}

impl TurnInputContributor for TestTurnInputContributor {
    fn contribute<'a>(
        &'a self,
        input: TurnInputContext<'a>,
        _extension_metrics: Option<Arc<dyn ExtensionMetrics>>,
        _session_store: &'a ExtensionData,
        _thread_store: &'a ExtensionData,
        _turn_store: &'a ExtensionData,
    ) -> ExtensionFuture<'a, Vec<Box<dyn ContextualUserFragment + Send>>> {
        Box::pin(async move {
            let environments = match self {
                Self::RecordEnvironments(environments) => environments,
                Self::Block(started) => {
                    started.notify_one();
                    return std::future::pending().await;
                }
            };
            let mut recorded_environments =
                environments.lock().expect("recorded environments lock");
            for environment in input.environments {
                recorded_environments.push(RecordedTurnInputEnvironment {
                    environment_id: environment.environment_id,
                    cwd: environment.cwd,
                    is_primary: environment.is_primary,
                });
            }
            Vec::new()
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RecordedTurnInputEnvironment {
    environment_id: String,
    cwd: PathUri,
    is_primary: bool,
}

fn skills_extensions() -> Arc<ExtensionRegistry<Config>> {
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install(&mut extensions, |config: &Config| SkillsExtensionConfig {
        include_instructions: config.include_skill_instructions,
        catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
        omit_descriptions: false,
        max_context_tokens: config.skill_max_context_tokens,
        bundled_skills_enabled: config.bundled_skills_enabled(),
        cloud_skill_enabled: config.cloud_skill_enabled,
    });
    Arc::new(extensions.build())
}

fn context_snapshot_options() -> ContextSnapshotOptions {
    ContextSnapshotOptions::default().rewrite_known_segments()
}

fn format_labeled_requests_snapshot(
    scenario: &str,
    sections: &[(&str, &ResponsesRequest)],
) -> String {
    context_snapshot::format_labeled_requests_snapshot(
        scenario,
        sections,
        &context_snapshot_options(),
    )
}

fn user_instructions_wrapper_count(request: &ResponsesRequest) -> usize {
    request
        .message_input_texts("user")
        .iter()
        .filter(|text| text.starts_with("# AGENTS.md instructions"))
        .count()
}

fn format_environment_context_subagents_snapshot(subagents: &[&str]) -> String {
    let subagents_block = if subagents.is_empty() {
        String::new()
    } else {
        let lines = subagents
            .iter()
            .map(|line| format!("    {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("\n  <subagents>\n{lines}\n  </subagents>")
    };
    let items = vec![json!({
        "type": "message",
        "role": "user",
        "content": [{
            "type": "input_text",
            "text": format!(
                "<environment_context>\n  <cwd>/tmp/example</cwd>\n  <shell>bash</shell>{subagents_block}\n</environment_context>"
            ),
        }],
    })];
    context_snapshot::format_context_snapshot(
        "Environment context with subagents",
        &[SnapshotEntry::items(&items)],
        &context_snapshot_options(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_input_contributors_receive_foreign_environment_cwds() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response_mock = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let recorded_environments = Arc::new(Mutex::new(Vec::new()));
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.turn_input_contributor(Arc::new(TestTurnInputContributor::RecordEnvironments(
        Arc::clone(&recorded_environments),
    )));
    let mut builder = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| config.project_doc_max_bytes = 0);
    let test = builder.build_with_auto_env(&server).await?;
    let mut selection = test.executor_environment().selection().clone();
    let environment_id = selection.environment_id.clone();
    let cwd = PathUri::parse(if cfg!(windows) {
        "file:///workspace"
    } else {
        "file:///C:/workspace"
    })?;
    assert!(cwd.to_abs_path().is_err());
    selection.cwd = cwd.clone();
    selection.workspace_roots = Vec::new();

    test.submit_turn_with_environments("inspect the foreign environment", Some(vec![selection]))
        .await?;

    let _request = response_mock.single_request();
    let recorded_environments = recorded_environments
        .lock()
        .expect("recorded environments lock")
        .clone();
    assert_eq!(
        recorded_environments,
        vec![RecordedTurnInputEnvironment {
            environment_id,
            cwd,
            is_primary: true,
        }]
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_during_extension_setup_preserves_prompt_on_resume() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resume"), ev_completed("resume")]),
    )
    .await;
    let started = Arc::new(Notify::new());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.turn_input_contributor(Arc::new(TestTurnInputContributor::Block(Arc::clone(
        &started,
    ))));
    let initial = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&server)
        .await?;

    let prompt = "Investigate the failing login test";
    initial
        .codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: prompt.into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    started.notified().await;
    initial.codex.submit(Op::Interrupt).await?;
    wait_for_event(&initial.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;

    let resumed = test_codex()
        .restart_with_auto_env(&server, &initial)
        .await?;
    let follow_up = "Just explain the cause";
    resumed.submit_text_turn(follow_up).await?;
    let messages = response.single_request().message_input_texts("user");
    let expected = [prompt, "<turn_aborted>", follow_up];
    let history = messages
        .iter()
        .filter_map(|text| text.lines().next())
        .filter(|line| expected.contains(line))
        .collect::<Vec<_>>();
    assert_eq!(history, expected);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_visible_environment_context_preserves_foreign_workspace_roots() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let response_mock = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let test = test_codex().build(&server).await?;
    let foreign_root = PathUri::parse("file:///C:/workspace")?;

    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "inspect the workspace".into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                permission_profile: Some(PermissionProfile::workspace_write()),
                environments: Some(TurnEnvironmentRequests::new(
                    test.config.cwd.clone(),
                    vec![TurnEnvironmentRequest {
                        environment_id: LOCAL_ENVIRONMENT_ID.to_string(),
                        cwd: PathUri::from_abs_path(&test.config.cwd),
                        workspace_roots: vec![foreign_root],
                        config: EnvironmentConfigState::FromThread,
                    }],
                )),
                ..Default::default()
            }),
        )
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let environment_context = response_mock
        .single_request()
        .message_input_texts("user")
        .into_iter()
        .find(|text| text.contains("<environment_context>"))
        .expect("model-visible environment context");
    assert!(
        environment_context.contains("<workspace_roots><root>C:\\workspace</root>"),
        "foreign workspace root should remain visible to the model: {environment_context}"
    );
    assert!(
        environment_context.contains("<entry access=\"write\"><path>C:\\workspace</path>"),
        "foreign workspace root should retain its permissions: {environment_context}"
    );

    Ok(())
}
