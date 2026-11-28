use super::prompt::GuardianTranscriptHistory;
use super::*;
use crate::config::Config;
use crate::config::Constrained;
use crate::config::NetworkProxySpec;
use crate::config::test_config;
use crate::context::ContextualUserFragment;
use crate::environment_selection::TurnEnvironmentState;
use crate::guardian::review::guardian_review_session_config;
use crate::guardian_review::ReviewRetrieval;
use crate::session::session::Session;
use crate::session::tests::update_turn_settings_for_test;
use crate::session::turn_context::TurnContext;
use crate::test_support;
use codex_analytics::GuardianApprovalRequestSource;
use codex_config::NetworkConstraints;
use codex_config::NetworkDomainPermissionToml;
use codex_config::NetworkDomainPermissionsToml;
use codex_config::types::McpServerConfig;
use codex_features::Feature;
use codex_guardian_context::ConversationTranscriptEntry;
use codex_guardian_context::ConversationTranscriptEntryKind;
use codex_guardian_reviewer::guardian_output_contract_prompt;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::AMAZON_BEDROCK_GPT_5_5_MODEL_ID;
use codex_model_provider_info::AMAZON_BEDROCK_PROVIDER_ID;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_models_manager::manager::StaticModelsManager;
use codex_network_proxy::NetworkProxyConfig;
use codex_prompts::GuardianPolicyInstructions;
use codex_prompts::ResolvedModelMessages;
use codex_protocol::ThreadId;
use codex_protocol::TranscriptFormat;
use codex_protocol::approvals::GuardianAssessmentAction;
use codex_protocol::approvals::NetworkApprovalProtocol;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::models::ContentItem;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::SandboxPermissions;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::GuardianAssessmentOutcome;
use codex_protocol::protocol::GuardianAssessmentStatus;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol_test_support::ContentItemTestExt;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use core_test_support::PathBufExt;
use core_test_support::TempDirExt;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::context_snapshot::SnapshotEntry;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_failed;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_path_buf;
use insta::Settings;
use insta::assert_snapshot;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn fixed_guardian_parent_session_id() -> ThreadId {
    ThreadId::from_string("11111111-1111-4111-8111-111111111111")
        .expect("fixed parent session id should be a valid UUID")
}

const GUARDIAN_MEMORY_CONTEXT_PROBE: &str = "guardian memory context probe";
const GUARDIAN_SKILL_NAME: &str = "guardian-context-probe";
const GUARDIAN_SKILL_BODY_PROBE: &str = "guardian skill body probe";

// The memories extension depends on codex-core, so this probe verifies the nested Guardian config
// at request assembly without introducing a circular test dependency.
struct GuardianMemoryContextEnabled(bool);

struct GuardianMemoryContextProbe;

impl codex_extension_api::ThreadLifecycleContributor<Config> for GuardianMemoryContextProbe {
    fn on_thread_start<'a>(
        &'a self,
        input: codex_extension_api::ThreadStartInput<'a, Config>,
    ) -> codex_extension_api::ExtensionFuture<'a, ()> {
        Box::pin(async move {
            input.thread_store.insert(GuardianMemoryContextEnabled(
                input.config.memories.use_memories,
            ));
        })
    }
}

impl codex_extension_api::ContextContributor for GuardianMemoryContextProbe {
    fn contribute_thread_context<'a>(
        &'a self,
        _session_store: &'a codex_extension_api::ExtensionData,
        thread_store: &'a codex_extension_api::ExtensionData,
    ) -> codex_extension_api::ExtensionFuture<'a, Vec<codex_extension_api::PromptFragment>> {
        Box::pin(async move {
            if thread_store
                .get::<GuardianMemoryContextEnabled>()
                .is_some_and(|enabled| enabled.0)
            {
                vec![codex_extension_api::PromptFragment::developer_policy(
                    GUARDIAN_MEMORY_CONTEXT_PROBE,
                    codex_extension_api::ContentItemKind(
                        "guardian.memory_context_probe".to_string(),
                    ),
                )]
            } else {
                Vec::new()
            }
        })
    }
}

async fn guardian_test_session_and_turn(
    server: &wiremock::MockServer,
) -> (Arc<Session>, Arc<TurnContext>) {
    guardian_test_session_and_turn_with_base_url(server.uri().as_str()).await
}

async fn guardian_test_session_turn_and_rx(
    server: &wiremock::MockServer,
) -> (
    Arc<Session>,
    Arc<TurnContext>,
    async_channel::Receiver<Event>,
) {
    let (mut session, mut turn, rx) =
        crate::session::tests::make_session_and_context_with_rx().await;
    Arc::get_mut(&mut session)
        .expect("session should be uniquely owned")
        .thread_id = fixed_guardian_parent_session_id();
    let mut config = (*turn.config).clone();
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    let config = Arc::new(config);
    let models_manager = test_support::models_manager_with_provider(
        config.codex_home.to_path_buf(),
        Arc::clone(&session.services.auth_manager),
        config.model_provider.clone(),
    );
    Arc::get_mut(&mut session)
        .expect("session should be uniquely owned")
        .services
        .models_manager = models_manager;
    crate::guardian::test_host::install(&session, &config);
    let turn_mut = Arc::get_mut(&mut turn).expect("turn should be uniquely owned");
    turn_mut.config = Arc::clone(&config);
    turn_mut.provider =
        create_model_provider(config.model_provider.clone(), turn_mut.auth_manager.clone());

    (session, turn, rx)
}

fn native_guardian_cwd(path: &str) -> LegacyAppPathString {
    LegacyAppPathString::from_abs_path(&test_path_buf(path).abs())
}

fn guardian_exec_command_request(id: &str) -> GuardianApprovalRequest {
    GuardianApprovalRequest::ExecCommand {
        id: id.to_string(),
        environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
        command: vec!["git".to_string(), "push".to_string()],
        cwd: test_path_buf("/repo/codex-rs/core").abs().into(),
        guardian_cwd: native_guardian_cwd("/repo/codex-rs/core"),
        sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
        additional_permissions: None,
        justification: Some("Need to push the reviewed docs fix.".to_string()),
        tty: false,
    }
}

#[tokio::test]
async fn isolated_review_returns_assessment_for_prepared_action() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let assessment = serde_json::json!({
        "risk_level": "medium",
        "user_authorization": "high",
        "outcome": "allow",
        "rationale": "Publishing the requested documentation change."
    });
    let mock = mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("assessment", &assessment.to_string()),
            ev_completed("review"),
        ]),
    )
    .await;
    let (session, turn) = guardian_test_session_and_turn(&server).await;
    seed_guardian_parent_history(&session, &turn).await;
    let history = session.clone_history().await;
    let later = codex_protocol::models::ResponseInputItem::Message {
        role: "user".into(),
        content: vec![codex_protocol::models::input_text(
            "Instruction added after capture.",
        )],
        phase: None,
    };
    session
        .record_conversation_items(&turn, turn.model_info(), &[later.into()])
        .await;
    let input = review::ReviewInput {
        history,
        context: GuardianReviewContext::from(&turn),
        request: guardian_exec_command_request("supplied-action"),
        reasons: ApprovalRequestReasons::default(),
        session,
    };
    let result = input
        .assess_isolated(
            codex_guardian_reviewer::ReviewDeadline::Unlimited,
            &CancellationToken::new(),
        )
        .await
        .expect("isolated assessment");
    assert_eq!(result, serde_json::from_value(assessment)?);
    let request = mock.single_request();
    let rendered = serde_json::to_string(&request.input())?;
    assert!(rendered.contains("Please check the repo visibility"));
    assert!(rendered.contains("Need to push the reviewed docs fix."));
    assert!(!rendered.contains("Instruction added after capture."));
    Ok(())
}

fn guardian_mcp_request(server: &str, tool_name: &str) -> GuardianApprovalRequest {
    GuardianApprovalRequest::McpToolCall {
        id: "mcp-1".to_string(),
        server: server.to_string(),
        tool_name: tool_name.to_string(),
        arguments: Some(serde_json::json!({
            "code": "await browser.open('https://example.com')",
        })),
        connector_id: Some("connector-1".to_string()),
        connector_name: Some("Connected tools".to_string()),
        connector_description: None,
        connected_account_email: None,
        tool_title: Some("Execute JavaScript".to_string()),
        tool_description: None,
        annotations: Some(GuardianMcpAnnotations {
            destructive_hint: None,
            open_world_hint: Some(true),
            read_only_hint: None,
        }),
        prompt_permissions: None,
    }
}

async fn guardian_test_session_and_turn_with_base_url(
    base_url: &str,
) -> (Arc<Session>, Arc<TurnContext>) {
    let (mut session, mut turn) = crate::session::tests::make_session_and_context().await;
    session.thread_id = fixed_guardian_parent_session_id();
    let mut config = (*turn.config).clone();
    config.model_provider.base_url = Some(format!("{base_url}/v1"));
    let config = Arc::new(config);
    let models_manager = test_support::models_manager_with_provider(
        config.codex_home.to_path_buf(),
        Arc::clone(&session.services.auth_manager),
        config.model_provider.clone(),
    );
    session.services.models_manager = models_manager;
    crate::guardian::test_host::install(&session, &config);
    turn.config = Arc::clone(&config);
    turn.provider = create_model_provider(config.model_provider.clone(), turn.auth_manager.clone());

    (Arc::new(session), Arc::new(turn))
}

async fn seed_guardian_parent_history(session: &Arc<Session>, turn: &Arc<TurnContext>) {
    session
        .record_conversation_items(
            turn.as_ref(),
            turn.model_info(),
            &[
                ResponseItem::Message {
                    status: None,
                    encrypted_content: None,
                    id: None,
                    role: "user".to_string(),
                    content: vec![ContentItem::InputText {
                        text: "Please check the repo visibility and push the docs fix if needed."
                            .to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCall {
                    status: None,
                    encrypted_content: None,
                    id: None,
                    name: "gh_repo_view".to_string(),
                    namespace: None,
                    arguments: "{\"repo\":\"openai/codex\"}".to_string(),
                    call_id: "call-1".to_string(),
                    encrypted_function_args: None,
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::FunctionCallOutput {
                    id: None,
                    call_id: Some("call-1".to_string()),
                    name: None,
                    namespace: None,
                    output: codex_protocol::models::FunctionCallOutputPayload::from_text(
                        "repo visibility: public".to_string(),
                    ),
                    internal_chat_message_metadata_passthrough: None,
                },
                ResponseItem::Message {
                    status: None,
                    encrypted_content: None,
                    id: None,
                    role: "assistant".to_string(),
                    content: vec![ContentItem::OutputText {
                        annotations: None,
                        logprobs: None,
                        text: "The repo is public; I now need approval to push the docs fix."
                            .to_string(),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ],
        )
        .await;
}

fn response_item_contains_message_text(item: &ResponseItem, needle: &str) -> bool {
    let ResponseItem::Message { content, .. } = item else {
        return false;
    };
    content.iter().any(|item| match item {
        ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
            text.contains(needle)
        }
        ContentItem::InputImage { .. } | ContentItem::InputAudio { .. } => false,
    })
}

fn format_guardian_requests_snapshot(
    scenario: &str,
    requests: &[(&str, &ResponsesRequest)],
) -> String {
    let bodies = requests
        .iter()
        .map(|(_, request)| {
            let mut body = request.body_json();
            // Project instructions depend on the checkout. Leave discovery enabled and omit
            // only this content from these snapshots, as the previous renderer did.
            for item in body["input"].as_array_mut().expect("request input") {
                if item["type"] == "message" && item["role"] == "user" {
                    item["content"]
                        .as_array_mut()
                        .expect("message content")
                        .retain(|part| {
                            !part["text"]
                                .as_str()
                                .is_some_and(|text| text.starts_with("# AGENTS.md instructions"))
                        });
                }
            }
            body
        })
        .collect::<Vec<_>>();
    let entries = requests
        .iter()
        .zip(&bodies)
        .map(|((label, _), body)| SnapshotEntry::body(body).labeled(label))
        .collect::<Vec<_>>();
    context_snapshot::format_context_snapshot(
        scenario,
        &entries,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    )
}

fn normalize_guardian_snapshot_paths(text: String) -> String {
    let mut text = text;
    for canonical_path in ["/repo/codex-rs/core", "/repo"] {
        let platform_path = test_path_buf(canonical_path).display().to_string();
        if platform_path == canonical_path {
            continue;
        }

        let escaped_platform_path = serde_json::to_string(&platform_path)
            .expect("test path should serialize")
            .trim_matches('"')
            .to_string();
        // Function-call JSON strings are escaped once more by the one-line item renderer.
        let rendered_platform_path = escaped_platform_path.replace('\\', "\\\\");
        text = text
            .replace(&rendered_platform_path, canonical_path)
            .replace(&escaped_platform_path, canonical_path)
            .replace(&platform_path, canonical_path);
    }
    text
}

fn guardian_prompt_text(items: &[codex_protocol::user_input::UserInput]) -> String {
    items
        .iter()
        .map(|item| match item {
            codex_protocol::user_input::UserInput::Text { text, .. } => text.as_str(),
            _ => "",
        })
        .collect::<String>()
}

fn last_user_message_text_from_body(body: &serde_json::Value) -> String {
    body["input"]
        .as_array()
        .expect("request input array")
        .iter()
        .filter(|item| item.get("role").and_then(serde_json::Value::as_str) == Some("user"))
        .filter_map(|item| item.get("content").and_then(serde_json::Value::as_array))
        .next_back()
        .expect("user message content")
        .iter()
        .filter(|span| span.get("type").and_then(serde_json::Value::as_str) == Some("input_text"))
        .filter_map(|span| span.get("text").and_then(serde_json::Value::as_str))
        .collect::<String>()
}

#[tokio::test(flavor = "current_thread")]
async fn build_guardian_prompt_prefers_retry_reason_over_approval_reason() -> anyhow::Result<()> {
    let (session, turn) = guardian_test_session_and_turn_with_base_url("http://localhost").await;
    seed_guardian_parent_history(&session, &turn).await;
    let context = GuardianReviewContext::from(&turn);

    let collected = collect_guardian_prompt_items_with_parent_turn(
        session.as_ref(),
        GuardianTranscriptHistory::Retained(session.conversation_history_snapshot().await.as_ref()),
        Some(&context),
        ApprovalRequestReasons {
            approval: Some("A policy rule requires approval.".to_string()),
            retry: Some("The sandbox blocked the initial command.".to_string()),
        },
        GuardianApprovalRequest::ExecCommand {
            id: "shell-1".to_string(),
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
            command: vec!["git".to_string(), "push".to_string()],
            cwd: test_path_buf("/repo/codex-rs/core").abs().into(),
            guardian_cwd: native_guardian_cwd("/repo/codex-rs/core"),
            sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
            additional_permissions: None,
            justification: None,
            tty: false,
        },
        /*is_selected_exec_output*/ None,
        /*reviewed_node_repl_evidence_sequence*/ 0,
    )
    .await?;
    let prompt = codex_guardian_reviewer::compose_guardian_prompt(
        collected.sections,
        &collected.profile,
        GuardianPromptMode::Full,
        collected.history_version,
        &collected.session_id,
        collected.node_repl_evidence_sequence,
    )?;

    let text = guardian_prompt_text(&prompt.context.into_user_inputs()?);
    assert!(text.contains("Retry reason:\nThe sandbox blocked the initial command.\n\n"));
    assert!(!text.contains("A policy rule requires approval."));

    Ok(())
}

fn collect_guardian_transcript_entries(
    history: &dyn codex_guardian_context::SectionHistory,
    node_repl_result_token_limit: usize,
) -> Vec<ConversationTranscriptEntry> {
    let mut profile = codex_guardian_context::ContextProfile::synchronous();
    profile.transcript.entry_limits.node_repl_output_tokens = node_repl_result_token_limit;
    prompt::collect_guardian_context(codex_guardian_context::SectionInput {
        target: profile.target,
        history,
        transcript: &profile.transcript,
        is_selected_exec_output: None,
        root_conversation: &[],
        root_conversation_candidates: None,
        trusted_user_answers: &[],
        planned_action: None,
        permissions: None,
        previous_reviews: None,
        trusted_tool: None,
        trusted_skill_paths: &[],
        images: None,
        node_repl: None,
    })
    .expect("collect Guardian context")
    .transcript_entries()
    .to_vec()
}

#[test]
fn collect_guardian_transcript_entries_skips_contextual_user_messages() {
    let items = vec![
        ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "<environment_context>\n<cwd>/tmp</cwd>\n</environment_context>".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::Message {
            status: None,
            encrypted_content: None,
            id: None,
            role: "assistant".to_string(),
            content: vec![ContentItem::OutputText {
                annotations: None,
                logprobs: None,
                text: "hello".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
    ];

    let entries = collect_guardian_transcript_entries(&items, GUARDIAN_MAX_TOOL_ENTRY_TOKENS);

    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0],
        ConversationTranscriptEntry {
            kind: ConversationTranscriptEntryKind::ProtectedAssistant,
            content: codex_guardian_context::TranscriptContent::Text("hello".to_string()),
            original_bytes: "hello".len(),
            retained_source: None,
        }
    );
}

#[tokio::test]
async fn guardian_prompt_rejects_oversized_environment_ids() -> anyhow::Result<()> {
    let (session, _) = crate::session::tests::make_session_and_context().await;
    for environment_id in ["a".repeat(256), "\u{1f}".repeat(256), "é".repeat(128)] {
        let mut action = GuardianApprovalRequest::RequestPermissions {
            id: "permissions".to_string(),
            environment_id,
            turn_id: "turn".to_string(),
            reason: None,
            permissions: Default::default(),
        };
        build_guardian_prompt_items(
            &session,
            /*retry_reason*/ None,
            action.clone(),
            GuardianPromptMode::Full,
        )
        .await?;
        let GuardianApprovalRequest::RequestPermissions { environment_id, .. } = &mut action else {
            unreachable!();
        };
        environment_id.push('a');
        let environment_id = environment_id.clone();
        assert_eq!(
            runtime::ReviewAction::from(action.clone())
                .action
                .expect("oversized environment IDs must remain routable to manual approval")["environment_id"],
            environment_id,
        );
        assert_eq!(
            build_guardian_prompt_items(
                &session,
                /*retry_reason*/ None,
                action,
                GuardianPromptMode::Full,
            )
            .await
            .err()
            .expect("oversized environment IDs must be rejected before Guardian inference")
            .to_string(),
            "approval environment id exceeds Guardian's 256-byte limit",
        );
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn build_guardian_prompt_items_keeps_required_node_repl_reviews_generic() -> anyhow::Result<()>
{
    let (session, mut turn) =
        guardian_test_session_and_turn_with_base_url("http://localhost").await;
    update_turn_settings_for_test(
        Arc::get_mut(&mut turn).expect("turn should be uniquely owned"),
        |settings| Arc::make_mut(&mut settings.model_info).node_repl_auto_review_required = true,
    );
    seed_guardian_parent_history(&session, &turn).await;
    let context = GuardianReviewContext::from(&turn);

    let collected = collect_guardian_prompt_items_with_parent_turn(
        session.as_ref(),
        GuardianTranscriptHistory::Retained(session.conversation_history_snapshot().await.as_ref()),
        Some(&context),
        ApprovalRequestReasons {
            approval: None,
            retry: Some("Retry the authorized browser inspection.".to_string()),
        },
        guardian_mcp_request("node_repl", "js"),
        /*is_selected_exec_output*/ None,
        /*reviewed_node_repl_evidence_sequence*/ 0,
    )
    .await?;
    let prompt = codex_guardian_reviewer::compose_guardian_prompt(
        collected.sections,
        &collected.profile,
        GuardianPromptMode::Full,
        collected.history_version,
        &collected.session_id,
        collected.node_repl_evidence_sequence,
    )?;

    let text = guardian_prompt_text(&prompt.context.into_user_inputs()?);
    assert!(text.contains("Assess the exact planned action below."));
    assert!(text.contains("Retry reason:\nRetry the authorized browser inspection."));
    assert!(text.contains("Planned action JSON:"));
    assert!(text.contains("\"tool\": \"mcp_tool_call\""));
    assert!(text.contains("\"server\": \"node_repl\""));
    assert!(text.contains("\"tool_name\": \"js\""));
    assert!(text.contains("await browser.open('https://example.com')"));
    assert!(!text.contains("# Computer and Browser Use"));

    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn build_guardian_prompt_items_explains_network_access_review_scope() -> anyhow::Result<()> {
    let (session, turn) = guardian_test_session_and_turn_with_base_url("http://localhost").await;
    seed_guardian_parent_history(&session, &turn).await;
    let cwd = PathUri::from_abs_path(&test_path_buf("/repo").abs());

    let prompt = build_guardian_prompt_items(
        session.as_ref(),
        Some("Network access to \"example.com\" is blocked by policy.".to_string()),
        GuardianApprovalRequest::NetworkAccess {
            id: "network-1".to_string(),
            turn_id: "turn-1".to_string(),
            environment_id: "local".to_string(),
            target: "https://example.com:443".to_string(),
            host: "example.com".to_string(),
            protocol: NetworkApprovalProtocol::Https,
            port: 443,
            trigger: Some(GuardianNetworkAccessTrigger {
                call_id: "call-1".to_string(),
                tool_name: "shell".to_string(),
                command: vec!["curl".to_string(), "https://example.com".to_string()],
                cwd,
                sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
                additional_permissions: None,
                justification: Some("Fetch the release metadata.".to_string()),
                tty: None,
            }),
        },
        GuardianPromptMode::Full,
    )
    .await?;

    let text = guardian_prompt_text(&prompt.context.into_user_inputs()?);
    assert!(text.contains("Below is a proposed network access request under review."));
    assert!(!text.contains("Network approval context:"));
    assert!(
        !text.contains(
            "This approval request is about network access to the target in the network access JSON below"
        )
    );
    assert!(
        text.contains(
            "When assessing this request, focus primarily on whether the triggering command is authorised by the user and whether it is within the rules."
        )
    );
    assert!(
        text.contains(
            "The user does not need to have explicitly authorised this exact network connection, as long as the network access is a reasonable consequence of the triggering command."
        )
    );
    assert!(text.contains("\"trigger\""));
    assert!(text.contains("Network access JSON:"));
    assert!(!text.contains("The Codex agent has requested the following action:"));
    assert!(!text.contains("Planned action JSON:"));
    assert!(!text.contains("Retry reason:"));
    assert!(!text.contains("Network access to \"example.com\" is blocked by policy."));

    let mut settings = Settings::clone_current();
    settings.set_snapshot_path("snapshots");
    settings.set_prepend_module_to_snapshot(false);
    settings.bind(|| {
        assert_snapshot!(
            "codex_core__guardian__tests__network_access_guardian_prompt_layout",
            normalize_guardian_snapshot_paths(text)
        );
    });

    Ok(())
}

#[test_case::test_case(Some("windows"), r"C:\workspace"; "windows")]
#[test_case::test_case(Some("linux"), "/C:/workspace"; "posix")]
#[test_case::test_case(None, r"C:\workspace"; "legacy")]
#[tokio::test]
async fn guardian_exec_command_uses_executor_cwd_convention(
    platform_os: Option<&str>,
    expected_cwd: &str,
) -> serde_json::Result<()> {
    let (_session, mut turn) = crate::session::tests::make_session_and_context().await;
    let mut executor = turn.initial_environments.primary().unwrap().clone();
    executor.selection.environment_id = codex_exec_server::REMOTE_ENVIRONMENT_ID.to_string();
    executor.executor_platform_os = platform_os.map(str::to_owned);
    turn.initial_environments
        .environments
        .push(TurnEnvironmentState::Ready(executor));
    let context = GuardianReviewContext::from(Arc::new(turn));
    let cwd = PathUri::parse("file:///C:/workspace").expect("valid executor cwd");
    let action = crate::tools::sandboxing::ApprovalAction::ExecCommand {
        id: "command-1".to_string(),
        environment_id: codex_exec_server::REMOTE_ENVIRONMENT_ID.to_string(),
        command: vec!["git".to_string(), "status".to_string()],
        hook_command: "git status".to_string(),
        cwd,
        sandbox_permissions: SandboxPermissions::UseDefault,
        additional_permissions: None,
        justification: None,
        tty: false,
        proposed_execpolicy_amendment: None,
    };
    let action = from_approval_action(action, &context)
        .request
        .expect("Guardian request should render executor cwd");

    assert_eq!(
        guardian_approval_request_to_json(&action)?,
        serde_json::json!({
            "tool": "exec_command",
            "environment_id": codex_exec_server::REMOTE_ENVIRONMENT_ID,
            "command": ["git", "status"],
            "cwd": expected_cwd,
            "sandbox_permissions": "use_default",
            "tty": false,
        }),
    );
    assert_eq!(
        guardian_assessment_action(&action).expect("reported approval action"),
        GuardianAssessmentAction::Command {
            source: codex_protocol::approvals::GuardianCommandSource::UnifiedExec,
            command: "git status".to_string(),
            cwd: LegacyAppPathString::from_string(expected_cwd),
        },
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum ApprovalCancellation {
    BeforeRouting,
    BeforeCachedResult,
}

#[test_case::test_case(ApprovalCancellation::BeforeRouting; "before_routing")]
#[test_case::test_case(ApprovalCancellation::BeforeCachedResult; "before_cached_result")]
#[tokio::test]
async fn cancelled_guardian_review_emits_terminal_abort_without_warning(
    moment: ApprovalCancellation,
) {
    let (mut session, turn, rx) = crate::session::tests::make_session_and_context_with_rx().await;
    let cancel_token = CancellationToken::new();
    match moment {
        ApprovalCancellation::BeforeRouting => cancel_token.cancel(),
        ApprovalCancellation::BeforeCachedResult => {
            struct CancelWhileApproving(CancellationToken);
            impl codex_extension_api::ApprovalReviewContributor for CancelWhileApproving {
                fn decide<'a>(
                    &'a self,
                    _input: &'a codex_extension_api::ApprovalDecisionInput<'_>,
                ) -> codex_extension_api::ExtensionFuture<
                    'a,
                    Option<codex_extension_api::ApprovalDecision>,
                > {
                    self.0.cancel();
                    Box::pin(async { Some(codex_extension_api::ApprovalDecision::Allow) })
                }
            }
            let mut extensions = codex_extension_api::ExtensionRegistryBuilder::<Config>::new();
            extensions
                .approval_review_contributor(Arc::new(CancelWhileApproving(cancel_token.clone())));
            Arc::get_mut(&mut session)
                .expect("unique test session")
                .services
                .extensions = Arc::new(extensions.build());
        }
    }

    let decision = super::decide_approval(
        Arc::clone(&session),
        &turn,
        "review-cancelled-guardian".to_string(),
        GuardianApprovalRequest::ApplyPatch {
            environment_id: "local".to_string(),
            id: "patch-1".to_string(),
            cwd: test_path_buf("/tmp").abs().into(),
            files: vec![test_path_buf("/tmp/guardian.txt").abs().into()],
            patch: "*** Begin Patch\n*** Update File: guardian.txt\n@@\n+hello\n*** End Patch"
                .to_string(),
        },
        ApprovalRequestReasons {
            approval: None,
            retry: None,
        },
        GuardianReviewOptions {
            require_guardian: true,
            plugin_attribution_override: None,
            approval_request_source: GuardianApprovalRequestSource::MainTurn,
            external_cancel: Some(cancel_token),
            require_synchronous_review: false,
        },
    )
    .await;

    assert_eq!(decision, Some(ReviewDecision::Abort));

    let mut guardian_statuses = Vec::new();
    let mut warnings = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event.msg {
            EventMsg::GuardianAssessment(event) => guardian_statuses.push(event.status),
            EventMsg::GuardianWarning(event) => warnings.push(event.message),
            _ => {}
        }
    }

    assert_eq!(
        guardian_statuses,
        match moment {
            ApprovalCancellation::BeforeRouting => vec![
                GuardianAssessmentStatus::InProgress,
                GuardianAssessmentStatus::Aborted
            ],
            ApprovalCancellation::BeforeCachedResult => vec![],
        }
    );
    assert!(warnings.is_empty());
}

enum GuardianTestCatalog {
    Bundled,
    Explicit,
    ParentOnly,
}

async fn guardian_request_model_for_auto_review(
    auto_review_model_override: Option<String>,
    catalog: GuardianTestCatalog,
) -> anyhow::Result<(
    String,
    String,
    String,
    codex_analytics::GuardianReviewAnalyticsResult,
)> {
    let server = start_mock_server().await;
    let guardian_assessment = serde_json::json!({
        "outcome": "allow",
    })
    .to_string();
    let request_log = mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-guardian"),
            ev_assistant_message("msg-guardian", &guardian_assessment),
            ev_completed("resp-guardian"),
        ]),
    )
    .await;

    let (mut session, mut turn) = guardian_test_session_and_turn(&server).await;
    match catalog {
        GuardianTestCatalog::Bundled => {}
        GuardianTestCatalog::Explicit => {
            let auth_manager = Arc::clone(&session.services.auth_manager);
            Arc::get_mut(&mut session)
                .expect("unique session")
                .services
                .models_manager = Arc::new(StaticModelsManager::new(
                Some(auth_manager),
                codex_models_manager::bundled_models_response().expect("valid catalog"),
                codex_models_manager::ModelOrigin::ExplicitConfig,
            ));
            crate::guardian::test_host::install(&session, &turn.config);
        }
        GuardianTestCatalog::ParentOnly => {
            let parent_model = turn.model_info().model.as_ref().clone();
            let auth_manager = Arc::clone(&session.services.auth_manager);
            let models_manager = StaticModelsManager::new(
                Some(auth_manager),
                ModelsResponse {
                    models: vec![parent_model],
                },
                codex_models_manager::ModelOrigin::ExplicitConfig,
            );
            Arc::get_mut(&mut session)
                .expect("session should be unique")
                .services
                .models_manager = Arc::new(models_manager);
            crate::guardian::test_host::install(&session, &turn.config);
        }
    }
    update_turn_settings_for_test(
        Arc::get_mut(&mut turn).expect("turn should be unique"),
        |settings| {
            Arc::make_mut(&mut settings.model_info).auto_review_model_override =
                auto_review_model_override
        },
    );
    let parent_model = turn.model_info().slug.clone();
    let preferred_model = turn.provider.approval_review_preferred_model().to_string();
    let parent_turn_id = turn.sub_id.clone();
    seed_guardian_parent_history(&session, &turn).await;

    let (outcome, analytics_result) = run_guardian_review_session_for_test(
        Arc::clone(&session),
        turn,
        GuardianApprovalRequest::ExecCommand {
            id: "shell-1".to_string(),
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
            command: vec!["git".to_string(), "push".to_string()],
            cwd: test_path_buf("/repo/codex-rs/core").abs().into(),
            guardian_cwd: native_guardian_cwd("/repo/codex-rs/core"),
            sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
            additional_permissions: None,
            justification: None,
            tty: false,
        },
        ApprovalRequestReasons {
            approval: None,
            retry: Some("Sandbox denied outbound git push to github.com.".to_string()),
        },
        /*external_cancel*/ None,
        /*max_attempts*/ 1,
    )
    .await;
    let GuardianReviewOutcome::Completed(_) = outcome else {
        panic!("expected guardian assessment");
    };

    let request = request_log.single_request();
    let request_body = request.body_json();
    core_test_support::responses::assert_parent_turn(&request_body, Some(parent_turn_id.as_str()))?;
    let request_model = request_body
        .get("model")
        .and_then(|value| value.as_str())
        .expect("guardian request should include a model")
        .to_string();

    Ok((
        request_model,
        parent_model,
        preferred_model,
        analytics_result,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_review_uses_model_catalog_override_when_preferred_review_model_exists()
-> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let override_model = "guardian-review-model-override".to_string();
    let (request_model, parent_model, preferred_model, analytics_result) =
        guardian_request_model_for_auto_review(
            Some(override_model.clone()),
            GuardianTestCatalog::Bundled,
        )
        .await?;

    assert_eq!(request_model, override_model);
    assert_ne!(request_model, parent_model);
    assert_ne!(request_model, preferred_model);
    assert_eq!(
        analytics_result.guardian_catalog_contains_auto_review,
        Some(true)
    );
    assert_eq!(
        analytics_result.guardian_default_review_model_id.as_deref(),
        Some(preferred_model.as_str())
    );
    assert_eq!(
        analytics_result.guardian_review_model_overridden,
        Some(true)
    );
    assert_eq!(
        analytics_result.guardian_review_model_override.as_deref(),
        Some(override_model.as_str())
    );
    assert_eq!(
        analytics_result.guardian_model_provider_id.as_deref(),
        Some(OPENAI_PROVIDER_ID)
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_review_uses_preferred_review_model_without_model_catalog_override()
-> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let (request_model, parent_model, preferred_model, analytics_result) =
        guardian_request_model_for_auto_review(
            /*auto_review_model_override*/ None,
            GuardianTestCatalog::Explicit,
        )
        .await?;

    assert_eq!(request_model, preferred_model);
    assert_ne!(request_model, parent_model);
    assert_eq!(
        analytics_result.guardian_catalog_contains_auto_review,
        Some(true)
    );
    assert_eq!(
        analytics_result.guardian_default_review_model_id.as_deref(),
        Some(preferred_model.as_str())
    );
    assert_eq!(
        analytics_result.guardian_review_model_overridden,
        Some(false)
    );
    assert_eq!(
        analytics_result.guardian_review_model_override.as_deref(),
        None
    );
    assert_eq!(
        analytics_result.guardian_model_provider_id.as_deref(),
        Some(OPENAI_PROVIDER_ID)
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_review_records_missing_auto_review_model_in_analytics_metadata()
-> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let (request_model, parent_model, preferred_model, analytics_result) =
        guardian_request_model_for_auto_review(
            /*auto_review_model_override*/ None,
            GuardianTestCatalog::ParentOnly,
        )
        .await?;

    assert_eq!(request_model, parent_model);
    assert_ne!(request_model, preferred_model);
    assert_eq!(
        analytics_result.guardian_catalog_contains_auto_review,
        Some(false)
    );
    assert_eq!(
        analytics_result.guardian_default_review_model_id.as_deref(),
        Some(preferred_model.as_str())
    );
    assert_eq!(
        analytics_result.guardian_review_model_overridden,
        Some(false)
    );
    assert_eq!(
        analytics_result.guardian_review_model_override.as_deref(),
        None
    );
    assert_eq!(
        analytics_result.guardian_model_provider_id.as_deref(),
        Some(OPENAI_PROVIDER_ID)
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_reused_trunk_ignores_stale_prior_turn_completion() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let request_log = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-guardian-1"),
                ev_assistant_message(
                    "msg-guardian-1",
                    "{\"risk_level\":\"low\",\"user_authorization\":\"high\",\"outcome\":\"allow\",\"rationale\":\"first guardian rationale\"}",
                ),
                ev_completed("resp-guardian-1"),
            ]),
            sse(vec![
                ev_response_created("resp-guardian-2"),
                ev_assistant_message(
                    "msg-guardian-2",
                    "{\"risk_level\":\"low\",\"user_authorization\":\"high\",\"outcome\":\"allow\",\"rationale\":\"second guardian rationale\"}",
                ),
                ev_completed("resp-guardian-2"),
            ]),
        ],
    )
    .await;

    let (session, turn) = guardian_test_session_and_turn(&server).await;
    let first_outcome = run_guardian_review_session_for_test(
        Arc::clone(&session),
        Arc::clone(&turn),
        GuardianApprovalRequest::ExecCommand {
            id: "shell-1".to_string(),
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
            command: vec!["git".to_string(), "push".to_string()],
            cwd: test_path_buf("/repo/codex-rs/core").abs().into(),
            guardian_cwd: native_guardian_cwd("/repo/codex-rs/core"),
            sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
            additional_permissions: None,
            justification: Some("Need to push the first docs fix.".to_string()),
            tty: false,
        },
        ApprovalRequestReasons::default(),
        /*external_cancel*/ None,
        /*max_attempts*/ 1,
    )
    .await;
    let (GuardianReviewOutcome::Completed(first_assessment), first_metadata) = first_outcome else {
        panic!("expected first guardian assessment");
    };
    assert_eq!(first_assessment.rationale, "first guardian rationale");
    assert!(matches!(
        first_metadata.guardian_session_kind,
        Some(codex_analytics::GuardianReviewSessionKind::TrunkNew)
    ));

    session
        .guardian_review_session()
        .expect("Guardian pool installed")
        .trunk()
        .await
        .expect("reviewer")
        .send_trunk_event_raw_for_test(Event {
            id: "stale-turn".to_string(),
            msg: EventMsg::TurnComplete(TurnCompleteEvent {
                root_turn_id: None,
                turn_id: "stale-turn".to_string(),
                started_at: None,
                last_agent_message: Some(
                    "{\"risk_level\":\"high\",\"user_authorization\":\"low\",\"outcome\":\"deny\",\"rationale\":\"stale guardian rationale\"}"
                        .to_string(),
                ),
                error: None,
                completed_at: None,
                duration_ms: None,
                time_to_first_token_ms: Some(1),
            }),
        })
        .await;

    let second_outcome = run_guardian_review_session_for_test(
        Arc::clone(&session),
        Arc::clone(&turn),
        GuardianApprovalRequest::ExecCommand {
            id: "shell-2".to_string(),
            environment_id: codex_exec_server::LOCAL_ENVIRONMENT_ID.to_string(),
            command: vec!["git".to_string(), "push".to_string()],
            cwd: test_path_buf("/repo/codex-rs/core").abs().into(),
            guardian_cwd: native_guardian_cwd("/repo/codex-rs/core"),
            sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
            additional_permissions: None,
            justification: Some("Need to push the second docs fix.".to_string()),
            tty: false,
        },
        ApprovalRequestReasons::default(),
        /*external_cancel*/ None,
        /*max_attempts*/ 1,
    )
    .await;
    let (GuardianReviewOutcome::Completed(second_assessment), second_metadata) = second_outcome
    else {
        panic!("expected second guardian assessment");
    };
    assert_eq!(second_assessment.outcome, GuardianAssessmentOutcome::Allow);
    assert_eq!(second_assessment.rationale, "second guardian rationale");
    assert!(matches!(
        second_metadata.guardian_session_kind,
        Some(codex_analytics::GuardianReviewSessionKind::TrunkReused)
    ));

    assert_eq!(
        request_log.requests().len(),
        2,
        "the reused trunk should wait for the real follow-up review"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_review_retries_transient_session_failure_then_approves() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let approval = serde_json::json!({
        "risk_level": "low",
        "user_authorization": "high",
        "outcome": "allow",
        "rationale": "retry succeeded",
    })
    .to_string();
    let request_log = mount_sse_sequence(
        &server,
        vec![
            sse_failed(
                "resp-session-failure",
                "server_is_overloaded",
                "temporary reviewer overload",
            ),
            sse(vec![
                ev_response_created("resp-approved"),
                ev_assistant_message("msg-approved", &approval),
                ev_completed("resp-approved"),
            ]),
        ],
    )
    .await;
    let (session, turn) = guardian_test_session_and_turn(&server).await;
    seed_guardian_parent_history(&session, &turn).await;

    let (outcome, metadata) = run_guardian_review_session_for_test(
        Arc::clone(&session),
        Arc::clone(&turn),
        guardian_exec_command_request("shell-session-retry"),
        ApprovalRequestReasons::default(),
        /*external_cancel*/ None,
        /*max_attempts*/ 3,
    )
    .await;

    let GuardianReviewOutcome::Completed(assessment) = outcome else {
        panic!("expected guardian assessment");
    };
    assert_eq!(assessment.outcome, GuardianAssessmentOutcome::Allow);
    assert_eq!(assessment.rationale, "retry succeeded");
    assert_eq!(metadata.attempt_count, 2);
    assert!(matches!(
        metadata.guardian_session_kind,
        Some(codex_analytics::GuardianReviewSessionKind::TrunkReused)
    ));
    assert_eq!(request_log.requests().len(), 2);
    Ok(())
}

enum RequiredGuardianReview {
    SandboxRetry,
    EscalatedPermission,
    LiveManagedModel,
    LiveManagedModelWithGuardianV2,
}

#[tokio::test]
async fn guardian_review_session_config_preserves_parent_network_proxy() {
    let mut parent_config = test_config().await;
    let network = NetworkProxySpec::from_config_and_constraints(
        NetworkProxyConfig::default(),
        Some(NetworkConstraints {
            enabled: Some(true),
            domains: Some(NetworkDomainPermissionsToml {
                entries: std::collections::BTreeMap::from([(
                    "github.com".to_string(),
                    NetworkDomainPermissionToml::Allow,
                )]),
            }),
            ..Default::default()
        }),
        parent_config.permissions.permission_profile(),
    )
    .expect("network proxy spec");
    parent_config.permissions.network = Some(network.clone());

    let guardian_config = build_guardian_review_session_config_for_test(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        /*live_network_config*/ None,
        "parent-active-model",
        Some(codex_protocol::openai_models::ReasoningEffort::Low),
        ReasoningSummary::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        ReviewRetrieval::ConversationHistory,
    )
    .expect("guardian config");

    assert_eq!(guardian_config.permissions.network, Some(network));
    assert_eq!(
        guardian_config.model,
        Some("parent-active-model".to_string())
    );
    assert_eq!(
        guardian_config.model_reasoning_effort,
        Some(codex_protocol::openai_models::ReasoningEffort::Low)
    );
    assert_eq!(
        guardian_config.permissions.approval_policy,
        Constrained::allow_only(AskForApproval::Never)
    );
    assert_eq!(
        guardian_config.permissions.permission_profile(),
        &PermissionProfile::read_only()
    );
}

#[tokio::test]
async fn guardian_review_session_config_clears_context_overrides_for_distinct_effective_model() {
    let server = start_mock_server().await;
    let (mut session, mut turn) = guardian_test_session_and_turn(&server).await;
    let auth_manager = Arc::clone(&session.services.auth_manager);
    Arc::get_mut(&mut session)
        .expect("unique session")
        .services
        .models_manager = Arc::new(StaticModelsManager::new(
        Some(auth_manager),
        codex_models_manager::bundled_models_response().expect("valid catalog"),
        codex_models_manager::ModelOrigin::ExplicitConfig,
    ));
    crate::guardian::test_host::install(&session, &turn.config);
    let mut config = (*turn.config).clone();
    config.model = Some("codex-auto-review".to_string());
    config.model_context_window = Some(900_000);
    config.model_auto_compact_token_limit = Some(600_000);
    Arc::get_mut(&mut turn)
        .expect("turn should be unique")
        .config = Arc::new(config);

    let guardian_config = guardian_review_session_config(
        session.as_ref(),
        &GuardianReviewContext::from(&turn),
        ReviewRetrieval::ConversationHistory,
    )
    .await
    .expect("guardian config")
    .spawn_config;

    assert_eq!(
        (
            guardian_config.model_context_window,
            guardian_config.model_auto_compact_token_limit,
        ),
        (None, None)
    );
}

#[tokio::test]
async fn guardian_review_session_config_preserves_context_overrides_for_same_effective_model() {
    let server = start_mock_server().await;
    let (mut session, mut turn) = guardian_test_session_and_turn(&server).await;
    let parent_model = turn.model_info().model.as_ref().clone();
    let auth_manager = Arc::clone(&session.services.auth_manager);
    Arc::get_mut(&mut session)
        .expect("session should be unique")
        .services
        .models_manager = Arc::new(StaticModelsManager::new(
        Some(auth_manager),
        ModelsResponse {
            models: vec![parent_model],
        },
        codex_models_manager::ModelOrigin::ExplicitConfig,
    ));
    let mut config = (*turn.config).clone();
    config.model = Some("stale-parent-model".to_string());
    config.model_context_window = Some(128_000);
    config.model_auto_compact_token_limit = Some(100_000);
    config.async_compaction_threshold_percent = 50;
    config.features.enable(Feature::AsyncCompaction).unwrap();
    Arc::get_mut(&mut turn)
        .expect("turn should be unique")
        .config = Arc::new(config);

    let mut context = GuardianReviewContext::from(&turn);
    context.reasoning_summary = ReasoningSummary::Detailed;
    context.personality = Some(codex_protocol::config_types::Personality::Friendly);
    let (review_model, _) = resolve_review_model(session.as_ref(), &context)
        .await
        .unwrap();
    let guardian_config = guardian_review_session_config(
        session.as_ref(),
        &context,
        ReviewRetrieval::ConversationHistory,
    )
    .await
    .expect("guardian config")
    .spawn_config;

    let request = super::review_session::review_turn(
        session.as_ref(),
        &context,
        &guardian_config,
        &review_model,
        Vec::new(),
        serde_json::json!({}),
    );
    assert_eq!(
        (
            request.thread_settings.summary,
            request.thread_settings.personality
        ),
        (Some(context.reasoning_summary), context.personality)
    );
    assert_eq!(
        (
            guardian_config.features.enabled(Feature::AsyncCompaction),
            guardian_config.async_compaction_threshold_percent,
        ),
        (true, 50)
    );
    assert_eq!(
        (
            guardian_config.model_context_window,
            guardian_config.model_auto_compact_token_limit,
        ),
        (Some(128_000), Some(100_000))
    );
}

#[tokio::test]
async fn guardian_review_session_config_uses_live_network_proxy_state() {
    let mut parent_config = test_config().await;
    let mut parent_network = NetworkProxyConfig {
        enabled: true,
        ..Default::default()
    };
    parent_network.set_allowed_domains(vec!["parent.example".to_string()]);
    parent_config.permissions.network = Some(
        NetworkProxySpec::from_config_and_constraints(
            parent_network,
            /*requirements*/ None,
            parent_config.permissions.permission_profile(),
        )
        .expect("parent network proxy spec"),
    );

    let mut live_network = NetworkProxyConfig {
        enabled: true,
        ..Default::default()
    };
    live_network.set_allowed_domains(vec!["github.com".to_string()]);

    let guardian_config = build_guardian_review_session_config_for_test(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        Some(live_network.clone()),
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummary::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        ReviewRetrieval::ConversationHistory,
    )
    .expect("guardian config");

    assert_eq!(
        guardian_config.permissions.network,
        Some(
            NetworkProxySpec::from_config_and_constraints(
                live_network,
                /*requirements*/ None,
                &PermissionProfile::read_only(),
            )
            .expect("live network proxy spec")
        )
    );
}

#[tokio::test]
async fn guardian_review_session_config_isolates_parent_customizations() {
    let defaults = ResolvedModelMessages::bundled().auto_review();
    let mut parent_config = test_config().await;
    let server: McpServerConfig =
        toml::from_str("command = \"docs-server\"").expect("deserialize MCP server");
    parent_config
        .mcp_servers
        .set(HashMap::from([("docs".to_string(), server)]))
        .expect("parent MCP servers are configurable");
    let disabled_features = [
        Feature::Apps,
        Feature::Plugins,
        Feature::GuardianV2,
        Feature::CodexHooks,
    ];
    for feature in disabled_features {
        parent_config
            .features
            .enable(feature)
            .expect("enable feature on parent config");
    }
    parent_config.include_apps_instructions = true;
    parent_config.include_skill_instructions = true;
    parent_config.memories.use_memories = true;
    parent_config.memories.dedicated_tools = true;
    parent_config.developer_instructions =
        Some("parent or managed config should not replace guardian policy".to_string());
    parent_config.notify = Some(vec![
        "/path/to/notify".to_string(),
        "turn-ended".to_string(),
    ]);

    let guardian_config = build_guardian_review_session_config_for_test(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        /*live_network_config*/ None,
        "active-model",
        /*reasoning_effort*/ None,
        ReasoningSummary::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        ReviewRetrieval::ConversationHistory,
    )
    .expect("guardian config");

    assert!(guardian_config.mcp_servers.get().is_empty());
    for feature in disabled_features {
        assert!(
            !guardian_config.features.enabled(feature),
            "{feature:?} should be disabled in the reviewer"
        );
    }
    assert!(!guardian_config.include_apps_instructions);
    assert!(!guardian_config.include_skill_instructions);
    assert!(!guardian_config.memories.use_memories);
    assert!(!guardian_config.memories.dedicated_tools);
    assert_eq!(guardian_config.notify, None);
    assert_eq!(guardian_config.developer_instructions, None);
    assert_eq!(
        guardian_config.base_instructions,
        Some(
            GuardianPolicyInstructions::new(
                TranscriptFormat::Line,
                defaults.policy,
                "",
                defaults.policy_template,
                guardian_output_contract_prompt(),
            )
            .render()
            .expect_text()
        )
    );
}

#[tokio::test]
async fn guardian_review_session_config_keeps_bedrock_provider_for_bedrock_gpt_5_5() {
    let mut parent_config = test_config().await;
    parent_config.model_provider_id = AMAZON_BEDROCK_PROVIDER_ID.to_string();
    parent_config.model_provider =
        ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None);

    let guardian_config = build_guardian_review_session_config_for_test(
        crate::guardian::test_host::build_reviewer_config(&parent_config).expect("reviewer config"),
        /*live_network_config*/ None,
        AMAZON_BEDROCK_GPT_5_5_MODEL_ID,
        Some(ReasoningEffort::Low),
        ReasoningSummary::default(),
        /*personality*/ None,
        ResolvedModelMessages::bundled(),
        ReviewRetrieval::ConversationHistory,
    )
    .expect("guardian config");

    let mut expected_model_provider =
        ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None);
    expected_model_provider.request_max_retries = Some(1);
    expected_model_provider.stream_max_retries = Some(1);
    assert_eq!(
        (
            guardian_config.model,
            guardian_config.model_provider_id,
            guardian_config.model_provider,
        ),
        (
            Some(AMAZON_BEDROCK_GPT_5_5_MODEL_ID.to_string()),
            AMAZON_BEDROCK_PROVIDER_ID.to_string(),
            expected_model_provider,
        )
    );
}
