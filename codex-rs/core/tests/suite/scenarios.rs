//! Multi-turn Astra scenarios snapshot the model-visible request history of shipped features.

#[path = "scenarios_turn_input_agent_message.rs"]
mod turn_input_agent_message;

#[path = "scenarios_multi_environment_mcp.rs"]
mod multi_environment_mcp;

use super::image_rollout::RecordingFileAttachmentStore;
use super::permissions_messages::PermissionPathScenario;
use codex_attachment_store::AttachmentStoreErrorKind;
use codex_core::RequestCountry;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use codex_analytics::CompactionTrigger;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_core::StartThreadOptions;
use codex_core::TurnInput;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_features::Feature;
use codex_history::RolloutItem;
use codex_login::CodexAuth;
use codex_models_manager::bundled_models_response;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ToolMessage;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::EventMsg;
#[cfg(not(target_os = "windows"))]
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use codex_protocol::user_input::UserInput;
use codex_skills_extension::SkillsExtensionConfig;
use codex_skills_extension::install;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::context_snapshot::SnapshotEntry;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_custom_tool_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_message_item_added;
use core_test_support::responses::ev_output_text_delta;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_wine_exec;
use core_test_support::stdio_server_bin;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::TestEnv;
use core_test_support::test_codex::configure_scenario_catalog;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::test_env;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use core_test_support::wait_for_mcp_server;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::oneshot;

#[path = "scenarios_injected_agent_mail.rs"]
mod injected_agent_mail;

#[path = "scenarios_dynamic_tools.rs"]
mod dynamic_tools;

#[path = "scenarios_audio_file_tests.rs"]
mod audio_file;

#[path = "scenarios_restored_history_prewarm.rs"]
mod restored_history_prewarm;

#[path = "scenarios_retained_tool_outputs.rs"]
mod retained_tool_outputs;

#[path = "scenarios_incremental_tools_resume.rs"]
mod incremental_tools_resume;

#[path = "scenarios_model_instructions.rs"]
mod model_instructions;

#[path = "scenarios/catalog_settings.rs"]
mod catalog_settings;

#[path = "scenarios_managed_human_approval_tests.rs"]
mod managed_human_approval;

#[path = "scenarios_context_management_tools.rs"]
mod context_management_tools;

#[path = "scenarios_agent_message_board.rs"]
mod agent_message_board;

#[path = "scenarios_mailbox_preemption_tests.rs"]
mod mailbox_preemption;

#[path = "scenarios_reserved_spawn.rs"]
mod reserved_spawn;

#[path = "host_turn_admission.rs"]
mod host_turn_admission;

#[path = "scenarios_partial_answers.rs"]
mod partial_answers;

#[path = "scenarios_guardian_async_elastic.rs"]
mod guardian_async_elastic;

#[path = "scenarios_guardian_direct_review.rs"]
pub(super) mod guardian_direct_review;

#[path = "scenarios_guardian_direct_mcp.rs"]
pub(super) mod guardian_direct_mcp;

#[path = "scenarios_guardian_extra_policy.rs"]
mod guardian_extra_policy;

#[path = "scenarios_guardian_conversation_history_tests.rs"]
mod guardian_conversation_history;

#[path = "scenarios_mcp_ema.rs"]
mod mcp_ema;

#[path = "scenarios_mcp_sharing.rs"]
mod mcp_sharing;

#[path = "scenarios_guardian_agent_messages_tests.rs"]
mod guardian_agent_messages;

#[path = "scenarios_guardian_heartbeat.rs"]
mod guardian_heartbeat;

#[path = "scenarios_preparation.rs"]
mod preparation;

#[path = "scenarios_content_filter.rs"]
mod content_filter;

#[path = "scenarios_provider_capabilities.rs"]
mod provider_capabilities;

#[path = "scenarios_web_search.rs"]
mod web_search;

#[path = "scenarios_mxc.rs"]
mod mxc;

#[path = "scenarios_skill_catalog_dedup.rs"]
mod skill_catalog_dedup;

#[path = "scenarios_compaction_tests.rs"]
mod compaction;

#[path = "scenarios_statusline_authoring_tests.rs"]
mod statusline_authoring;

#[path = "scenarios_budget_context.rs"]
mod budget_context;

#[path = "scenarios_world_state_prefix_tests.rs"]
mod world_state_prefix;

fn skills_extensions() -> Arc<ExtensionRegistry<Config>> {
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install(&mut extensions, |config: &Config| SkillsExtensionConfig {
        include_instructions: config.include_skill_instructions,
        catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
        omit_descriptions: config
            .features
            .enabled(codex_features::Feature::OmitSkillDescriptions),
        max_context_tokens: config.skill_max_context_tokens,
        bundled_skills_enabled: config.bundled_skills_enabled(),
        cloud_skill_enabled: config.cloud_skill_enabled,
        shadow_selection_enabled: config.features.enabled(Feature::SkillSearch),
    });
    Arc::new(extensions.build())
}

fn write_skill(path: &Path, name: &str, description: &str, body: &str) -> Result<PathBuf> {
    fs::create_dir_all(path)?;
    let skill = path.join("SKILL.md");
    fs::write(
        &skill,
        format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
    )?;
    Ok(fs::canonicalize(skill)?)
}

struct ScenarioSkills {
    outline: PathBuf,
    agenda: PathBuf,
    summarize: PathBuf,
    final_check: PathBuf,
}

fn write_scenario_capabilities(home: &TempDir) -> Result<ScenarioSkills> {
    fs::write(
        home.path().join("config.toml"),
        "[features]\nplugins = true\n\n[skills.bundled]\nenabled = false\n\n[plugins.\"calendar@test\"]\nenabled = true\n\n[plugins.\"notes@test\"]\nenabled = true\n",
    )?;
    let plugin_cache = home.path().join("plugins/cache/test");
    for (name, description) in [
        ("calendar", "Prepare a team schedule"),
        ("notes", "Summarize meeting notes"),
    ] {
        let manifest = plugin_cache
            .join(name)
            .join("local/.codex-plugin/plugin.json");
        fs::create_dir_all(manifest.parent().expect("manifest parent"))?;
        fs::write(
            manifest,
            json!({ "name": name, "description": description }).to_string(),
        )?;
    }

    Ok(ScenarioSkills {
        outline: write_skill(
            &home.path().join("skills/outline"),
            "outline",
            "Draft a project outline",
            "List the goals and owners.",
        )?,
        agenda: write_skill(
            &plugin_cache.join("calendar/local/skills/agenda"),
            "agenda",
            "Plan a team agenda",
            "List meetings with dates and attendees.",
        )?,
        summarize: write_skill(
            &plugin_cache.join("notes/local/skills/summarize"),
            "summarize",
            "Summarize team notes",
            "Extract decisions and action items.",
        )?,
        final_check: write_skill(
            &home.path().join("skills/final-check"),
            "final-check",
            "Review a final brief",
            "Check that the brief has an owner for every action.",
        )?,
    })
}

fn text(value: &str) -> UserInput {
    UserInput::Text {
        text: value.to_string(),
        text_elements: Vec::new(),
    }
}

fn plugin(name: &str) -> UserInput {
    UserInput::Mention {
        name: name.to_string(),
        path: format!("plugin://{name}@test"),
    }
}

fn configure_catalog_plugin_scenario(config: &mut Config) {
    configure_scenario_catalog(config);
    config.workspace_roots = vec![config.cwd.clone()];
    let stack = &config.config_layer_stack;
    let fixture_config = stack.effective_config();
    // Keep the fixture's plugin and App policy while avoiding discovery of the real
    // $HOME/.agents/skills, which a User layer adds alongside the fixture's skills.
    config.config_layer_stack = ConfigLayerStack::new(
        vec![ConfigLayerEntry::new(
            ConfigLayerSource::System {
                file: config.codex_home.join("config.toml"),
            },
            fixture_config,
        )],
        stack.requirements().clone(),
        stack.requirements_toml().clone(),
    )
    .expect("isolated plugin scenario config")
    .with_cloud_config_binding(stack.cloud_config_binding().cloned());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admitted_prompt_id_reaches_responses() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(|config| {
        configure_scenario_catalog(config);
        config.include_environment_context = false;
    });
    let test = builder.build_with_auto_env(&server).await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_completed("first")]),
            sse(vec![ev_completed("second")]),
        ],
    )
    .await;
    let uuid = uuid::Uuid::new_v4();
    for id in [Some(uuid), None] {
        let mut request = TurnInputRequest::user_input(vec![text("Repeat this input.")]);
        request.user_item_uuid = id;
        test.codex.start_or_steer_turn(request).await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let reserved = codex_protocol::ResponseItemId::for_admitted_user_input(uuid);
    for (index, request) in requests.iter().enumerate() {
        let input = request.input();
        let prompts: Vec<_> = input
            .iter()
            .filter(|item| {
                item["role"] == "user" && item["content"][0]["text"] == "Repeat this input."
            })
            .collect();
        assert_eq!(prompts.len(), index + 1);
        assert_eq!(prompts[0]["id"], reserved.as_str());
        if let Some(legacy) = prompts.get(1) {
            let id = legacy["id"].as_str().expect("legacy message id");
            assert!(id.starts_with("msg_") && !id.starts_with("msg_input_"));
        }
    }
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "An admitted prompt and an ordinary prompt with identical text reach Responses on successive turns.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

// The shared MCP scenario is compiled only on non-Windows hosts.
#[cfg(not(target_os = "windows"))]
#[test_case::test_case("PreToolUse"; "pre_tool_use")]
#[test_case::test_case("PostToolUse"; "post_tool_use")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_failure_blocks_tool_execution(event: &'static str) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "requires a Windows test_stdio_server in the Wine-exec environment"
    );
    let requests =
        super::hooks_mcp::failed_mcp_hook_scenario(event, "block", "unavailable-scanner").await?;
    let (name, description) = if event == "PreToolUse" {
        (
            "hook_failure_blocks_tool_execution",
            "A required PreToolUse check fails; onFailure:block rejects the tool call and reports the failure to the model.",
        )
    } else {
        (
            "hook_failure_blocks_tool_result",
            "A required PostToolUse check fails; onFailure:block withholds the completed tool's result and reports the failure to the model.",
        )
    };
    insta::assert_snapshot!(
        name,
        context_snapshot::format_request_history_snapshot(
            description,
            &requests,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test]
async fn hook_failure_blocks_completion_until_recovery() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("draft", "initial draft"),
                ev_completed("resp-1"),
            ]),
            sse(vec![
                ev_assistant_message("final", "reviewed draft"),
                ev_completed("resp-2"),
            ]),
        ],
    )
    .await;
    let test = test_codex()
        .with_pre_build_hook(|home| {
            super::hooks::write_stop_hook(home, &["failed check"], Some("block"))
                .expect("write failing stop hook");
        })
        .with_config(core_test_support::hooks::trust_discovered_hooks)
        // Command hooks execute on the host and need a host-native working directory.
        .build(&server)
        .await?;
    test.submit_turn("write a draft").await?;
    let requests = responses.requests();
    assert_eq!(requests.len(), 2);
    let mut bodies = requests
        .iter()
        .map(core_test_support::responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    for body in &mut bodies {
        // Normalize the hook run's temporary path before snapshot truncation and hashing.
        body["input"] = serde_json::from_str(&body["input"].to_string().replace(
            test.codex_home_path().to_string_lossy().as_ref(),
            "<CODEX_HOME>",
        ))?;
    }
    let entries = bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    insta::assert_snapshot!(
        "hook_failure_blocks_completion_until_recovery",
        context_snapshot::format_context_snapshot(
            "A Stop hook fails once with onFailure:block; completion resumes only after a subsequent hook run succeeds.",
            &entries,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[tokio::test]
async fn cached_stdio_stays_dormant_in_a_new_chat_until_first_use() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server binary");
    let requests = super::mcp_tool_cache::cached_stdio_first_use_scenario().await?;
    let entries = requests.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    insta::assert_snapshot!(context_snapshot::format_context_snapshot(
        "A new chat uses a cached MCP catalog for unrelated work, then calls echo. The live server updates the tool definitions and marks cwd as app-only.",
        &entries,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn realtime_attachment_replacement_preserves_handoff_context() -> Result<()> {
    let requests = super::realtime_attachment::attachment_replacement_scenario().await?;
    insta::assert_snapshot!(
        "realtime_attachment_replacement",
        context_snapshot::format_request_history_snapshot(
            "A replacement fences an older pending connection and stale stops; only the selected call starts a Codex handoff.",
            &requests,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

/// Expiring files change request copies while canonical history retains the original references.
/// A shared barrier requires the three distinct file IDs to resolve concurrently on each request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_images_are_rechecked_without_rewriting_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let image_store = Arc::new(RecordingFileAttachmentStore {
        resolve_barrier: Some(Arc::new(tokio::sync::Barrier::new(/*n*/ 3))),
        ..Default::default()
    });
    let test = test_codex()
        .with_model("gpt-6-astra")
        .with_image_store(image_store.clone())
        .with_config(configure_scenario_catalog)
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("first", "The images are available."),
                ev_completed("first"),
            ]),
            sse(vec![
                ev_assistant_message("second", "Some images are no longer available."),
                ev_completed("second"),
            ]),
        ],
    )
    .await;
    let file_ids = [
        "file_expiring",
        "file_available",
        "file_expiring",
        "file_backend_error",
    ];
    let mut input = vec![text("Compare these images.")];
    input.extend(file_ids.map(|file_id| UserInput::Image {
        image: ImageReference::File {
            file_id: file_id.to_string(),
        },
        detail: Some(ImageDetail::High),
    }));
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(input))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(
        *image_store.resolves.lock().expect("resolves lock"),
        HashMap::from([
            ("file_expiring".to_string(), 1),
            ("file_available".to_string(), 1),
            ("file_backend_error".to_string(), 1),
        ])
    );

    image_store
        .resolve_errors
        .lock()
        .expect("resolve errors lock")
        .extend([
            (
                "file_expiring".to_string(),
                AttachmentStoreErrorKind::NotFound,
            ),
            (
                "file_backend_error".to_string(),
                AttachmentStoreErrorKind::Backend,
            ),
        ]);
    test.submit_text_turn("Compare them again.").await?;
    assert_eq!(
        *image_store.resolves.lock().expect("resolves lock"),
        HashMap::from([
            ("file_expiring".to_string(), 2),
            ("file_available".to_string(), 2),
            ("file_backend_error".to_string(), 2),
        ])
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .body_json()
            .to_string()
            .contains("file_expiring")
    );
    let unavailable_parts = requests[1]
        .input()
        .into_iter()
        .filter_map(|item| {
            item["internal_chat_message_metadata_passthrough"]["content_item_kinds"]
                .as_array()
                .cloned()
        })
        .flatten()
        .filter(|kind| kind == "images.unavailable")
        .count();
    assert_eq!(unavailable_parts, 2);
    assert!(requests[1].body_contains_text("[image unavailable]"));
    assert!(
        !requests[1]
            .body_json()
            .to_string()
            .contains("file_expiring")
    );
    assert!(
        requests[1]
            .body_json()
            .to_string()
            .contains("file_backend_error")
    );
    assert!(
        requests[1]
            .body_json()
            .to_string()
            .contains("file_available")
    );

    let recorded_images = test
        .codex
        .load_history(/*include_archived*/ false)
        .await?
        .items
        .into_iter()
        .filter_map(|item| match item {
            RolloutItem::ResponseItem(envelope) => match envelope.item {
                ResponseItem::Message { content, .. } => Some(content),
                _ => None,
            },
            _ => None,
        })
        .flatten()
        .filter(|content| matches!(content, ContentItem::InputImage { .. }))
        .collect::<Vec<_>>();
    assert_eq!(
        recorded_images,
        file_ids.map(|file_id| ContentItem::InputImage {
            image: ImageReference::File {
                file_id: file_id.to_string()
            },
            detail: Some(ImageDetail::High),
        })
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Available file references pass through. A later request replaces missing files, preserves references on backend errors, rechecks each distinct ID once, and keeps canonical history intact.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_forwards_mixed_mcp_content() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server binary");
    let server = start_mock_server().await;
    let (_test, response) = super::code_mode::run_code_mode_turn_with_rmcp_model(
        &server,
        "Show the caption and image from the MCP image tool.",
        r#"const result = await tools.mcp__rmcp__image_scenario({scenario: "text_then_image", caption: "sample"});
content(result.content);"#,
        "gpt-5.5",
    )
    .await?;
    let output = response.single_request().custom_tool_call_output("call-1");
    assert_eq!(output["output"][1]["text"], "sample");
    assert_eq!(output["output"][2]["type"], "input_image");
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Code Mode forwards MCP text and image blocks to the model in their original order.",
        &core_test_support::responses::received_responses_requests(&server).await,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_mode_mcp_schema_limits_preserve_explicit_overrides() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let requests = super::code_mode::mcp_schema_max_bytes_scenario().await?;
    insta::assert_snapshot!(
        "code_mode_mcp_schema_limits",
        context_snapshot::format_request_history_snapshot(
            "Code Mode exposes explicit MCP schema limits in its prompt and runtime tool catalog.",
            &requests,
            &ContextSnapshotOptions::default()
                .rewrite_known_segments()
                .include_request_settings(),
        )
    );
    Ok(())
}

#[test_case::test_case(ToolMode::Direct; "direct")]
#[test_case::test_case(ToolMode::CodeModeOnly; "code_mode")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_tool_discovery_in_same_turn(tool_mode: ToolMode) -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "requires a Windows test_stdio_server binary");
    let requests = super::rmcp_client::mcp_tool_discovery_scenario(
        tool_mode, /*invalidation*/ None, /*enabled*/ true,
    )
    .await?;
    let mut bodies = requests
        .iter()
        .map(core_test_support::responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    // Cargo and Bazel can serialize embedded JSON in different key orders.
    // Normalize each output text before snapshot truncation and hashing.
    for body in &mut bodies {
        for item in body["input"].as_array_mut().expect("request input") {
            if item["type"] != "function_call_output" && item["type"] != "custom_tool_call_output" {
                continue;
            }
            let parts = match &mut item["output"] {
                serde_json::Value::Array(parts) => parts
                    .iter_mut()
                    .map(|part| &mut part["text"])
                    .collect::<Vec<_>>(),
                output => vec![output],
            };
            for part in parts {
                let text = part.as_str().expect("text output");
                let mut normalized = context_snapshot::normalize_json_lines(text);
                if text.ends_with('\n') {
                    normalized.push('\n');
                }
                *part = normalized.into();
            }
        }
    }
    let entries = bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    insta::assert_snapshot!(
        format!("mcp_tool_discovery_{tool_mode:?}"),
        context_snapshot::format_context_snapshot(
            "An MCP discovery call announces a new tool, which is called in the same turn.",
            &entries,
            &ContextSnapshotOptions::default()
                .rewrite_known_segments()
                .include_request_settings(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_browser_auth_resolves_user_prompt() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");
    use super::mcp_subagent_elicitation::Caller;
    use super::mcp_subagent_elicitation::RequestKind;
    use super::mcp_subagent_elicitation::mcp_server_elicitation_scenario;

    let requests =
        mcp_server_elicitation_scenario(Caller::Subagent, RequestKind::BrowserAuth).await?;
    let snapshot = context_snapshot::format_request_history_snapshot(
        "A subagent waits for an MCP browser sign-in prompt, then receives the accepted response and continues.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    );
    let snapshot = regex_lite::Regex::new(r"Wall time: [0-9]+(?:\.[0-9]+)? seconds")?
        .replace_all(&snapshot, "Wall time: <DURATION> seconds")
        .into_owned();
    insta::assert_snapshot!("subagent_browser_auth", snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_nested_elicitation_request_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(Ok(()), "the MCP fixture requires a host Python interpreter");

    let requests = super::guardian_mcp_elicitation::nested_elicitation_request_history().await?;
    assert_eq!(requests.len(), 5);
    let snapshot = context_snapshot::format_request_history_snapshot(
        "A Node REPL invocation waits for two independent Guardian reviews. The follow-up review uses a transcript delta and receives the same live enclosing call.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    let snapshot = regex_lite::Regex::new(r"Wall time: [0-9]+(?:\.[0-9]+)? seconds")?
        .replace_all(&snapshot, "Wall time: <DURATION> seconds");
    let snapshot = regex_lite::Regex::new(
        r#"(The active permission profile for environment )"(?:local|remote)""#,
    )?
    .replace_all(&snapshot, "$1\"<ENVIRONMENT>\"");
    insta::assert_snapshot!("guardian_nested_elicitation", snapshot);
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_code_mode_messaging_request_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    skip_if_wine_exec!(
        Ok(()),
        "Guardian approval actions require host-native paths"
    );
    let mut requests =
        super::guardian_subagent_authorization::code_mode_guardian_request_history().await?;
    let root =
        requests.first().expect("root model request").body_json()["client_metadata"]["thread_id"]
            .clone();
    requests.sort_by_key(|request| {
        let body = request.body_json();
        let metadata = &body["client_metadata"];
        if metadata["x-openai-subagent"] == "guardian" {
            2
        } else {
            usize::from(metadata["thread_id"] != root)
        }
    });
    let mut snapshot = context_snapshot::format_request_history_snapshot(
        "A root uses Code Mode to send a confirmation and receives a real user reply; a worker then requests an action that Guardian reviews with the confirmed question as assistant context. Independent model streams are grouped as root, worker, then Guardian.",
        &requests,
        &ContextSnapshotOptions::default().rewrite_known_segments(),
    );
    for (pattern, replacement) in [
        (
            r#"(?m)^(\s*"environment_id": )"(?:local|remote)""#,
            "$1\"<ENVIRONMENT>\"",
        ),
        (
            r#"(For this action on environment )"(?:local|remote)","#,
            "$1\"<ENVIRONMENT>\",",
        ),
        (r#"(?m)^(\s*"cwd": )"[^"]*""#, "$1\"<CWD>\""),
        (
            r#""command": \[\s*(?:"[^"]*",\s*)*"true"\s*\]"#,
            "\"command\": [\"<SHELL>\", \"true\"]",
        ),
        (
            r#"\{"type":"text","text":"Message sent\."\}"#,
            r#"{"text":"Message sent.","type":"text"}"#,
        ),
        (
            r#"\{"cmd":"true","sandbox_permissions":"require_escalated","justification":"Review the production deployment\."\}"#,
            r#"{"cmd":"true","justification":"Review the production deployment.","sandbox_permissions":"require_escalated"}"#,
        ),
    ] {
        snapshot = regex_lite::Regex::new(pattern)?
            .replace_all(&snapshot, replacement)
            .into_owned();
    }
    insta::assert_snapshot!("guardian_code_mode_messaging", snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_waits_for_its_inherited_environment_configuration() -> Result<()> {
    skip_if_no_network!(Ok(()));

    use super::remote_env::spawn_tests::PendingSpawnCase;
    use super::remote_env::spawn_tests::pending_subagent_scenario;

    let requests =
        pending_subagent_scenario(PendingSpawnCase::TurnSettings, configure_scenario_catalog)
            .await?;
    let labels = [
        "parent delegates while the environment is starting",
        "parent waits for the worker",
        "child sees the inherited starting environment",
        "child receives the ready result and updated environment",
        "parent receives the child result",
    ];
    assert_eq!(requests.len(), labels.len());
    let entries = requests
        .iter()
        .zip(labels)
        .map(|(request, label)| SnapshotEntry::body(request).labeled(label))
        .collect::<Vec<_>>();
    let snapshot = context_snapshot::format_context_snapshot(
        "A parent spawns a child before the selected environment is configured. The child sees it starting, waits, and receives the ready result after an ordinary parent turn-settings update.",
        &entries,
        &ContextSnapshotOptions::default(),
    );
    // Keep every request and its environment context; collapse unrelated guidance repeated per window.
    let mut snapshot = snapshot;
    for (pattern, replacement) in [
        (
            r"(?s)<permissions instructions>.*?</permissions instructions>",
            "<PERMISSIONS_INSTRUCTIONS>",
        ),
        (
            r"(?s)<environments_instructions>.*?</environments_instructions>",
            "<ENVIRONMENTS_INSTRUCTIONS>",
        ),
        (
            r"(?s)<multi_agent_role>([^\n]+)\n.*?</multi_agent_role>[^\n]*",
            "${1}\n    <STANDARD_MULTI_AGENT_INSTRUCTIONS>",
        ),
        (
            r#"(environment_id"\s*:\s*"|<environment id=")(?:local|remote)"#,
            "${1}<ENVIRONMENT>",
        ),
    ] {
        snapshot = regex_lite::Regex::new(pattern)?
            .replace_all(&snapshot, replacement)
            .into_owned();
    }
    // Windows guidance appears when the executor is ready, including under Wine.
    let snapshot_name =
        if core_test_support::test_target_os() == core_test_support::TestTargetOs::Windows {
            "subagent_inherits_pending_environment_windows"
        } else {
            "subagent_inherits_pending_environment"
        };
    insta::assert_snapshot!(snapshot_name, snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_search_rollout_request_context() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![sse(vec![ev_completed("indexed-search-request")])],
    )
    .await;
    let test = test_codex()
        .with_model("gpt-5.4")
        .with_config(|config| {
            config.workspace_roots = vec![config.cwd.clone()];
        })
        .with_pre_build_hook(|codex_home| {
            std::fs::write(
                codex_home.join("config.toml"),
                "[features]\nweb_search_indexed_default = true\n",
            )
            .expect("write indexed search rollout config");
        })
        .build_with_auto_env(&server)
        .await?;

    test.submit_text_turn("Find the latest release notes.")
        .await?;
    let requests = mock.requests();
    let body = requests[0].body_json();
    assert_eq!(
        body["tools"]
            .as_array()
            .and_then(|tools| { tools.iter().find(|tool| tool["type"] == "web_search") }),
        Some(&json!({
            "type": "web_search",
            "external_web_access": true,
            "indexed_web_access": true,
        })),
    );
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "A restricted thread with the indexed-search rollout enabled advertises indexed web search in its first model request.",
        &requests,
        &ContextSnapshotOptions::default().include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prediction_fork_inherits_parent_context() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let requests = super::reasoning_effort_override::prediction_fork_requests().await?;
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "A parent pins high request effort, then selects low. Its ephemeral prediction fork inherits the context and baseline, then selects medium on its first turn. Continuing the parent at medium produces the same request.",
        &requests,
        &ContextSnapshotOptions::default().include_request_settings(),
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guardian_checkpoint_migration_request_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    use super::guardian_checkpoint_migration::migration_scenario;
    let requests = migration_scenario().await?;
    let mut snapshot = context_snapshot::format_request_history_snapshot(
        "An old checkpoint retains a user restriction, assistant questions, and a verified answer. Incompatible automatic compaction keeps legacy review across restart with its saved answer; compatible manual compaction immediately activates thread-owned review.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    );
    // Normalize executor IDs, paths and shell wrappers in the reviewed actions.
    for (pattern, replacement) in [
        (
            r#"(?m)^(\s*"environment_id": )"(?:local|remote)""#,
            "$1\"<ENVIRONMENT>\"",
        ),
        (
            r#"(The active permission profile for environment )"(?:local|remote)""#,
            "$1\"<ENVIRONMENT>\"",
        ),
        (r#"(?m)^(\s*"cwd": )"[^"]*""#, "$1\"<CWD>\""),
        (
            r#""command": \[\s*(?:"[^"]*",\s*)*"exit 0"\s*\]"#,
            "\"command\": [\"<SHELL>\", \"exit 0\"]",
        ),
    ] {
        snapshot = regex_lite::Regex::new(pattern)?
            .replace_all(&snapshot, replacement)
            .into_owned();
    }
    insta::assert_snapshot!("guardian_checkpoint_migration", snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn app_tool_exposure_request_history() -> Result<()> {
    let requests = super::app_tool_exposure::connector_exposure_requests(
        super::app_tool_exposure::ExposureCase::non_deferred(
            codex_protocol::openai_models::ToolMode::CodeModeOnly,
        ),
    )
    .await?;
    insta::assert_snapshot!(
        "app_tool_exposure_CodeModeOnly",
        context_snapshot::format_request_history_snapshot(
            "A non-deferred connector is called through code mode while another connector stays deferred.",
            &requests,
            &ContextSnapshotOptions::default()
                .rewrite_known_segments()
                .include_request_settings(),
        )
    );
    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_catalog_refresh_preserves_tools_and_history() -> Result<()> {
    let requests = super::spawn_agent_description::model_catalog_refresh_requests(
        MultiAgentVersion::V1,
        /*model_catalog_in_context*/ true,
    )
    .await?;
    insta::assert_snapshot!(context_snapshot::format_request_history_snapshot(
        "Catalog refreshes append the updated listing once while preserving tools and prior input.",
        &requests,
        &ContextSnapshotOptions::default().include_request_settings(),
    ));
    Ok(())
}

#[test_case::test_case(PermissionPathScenario::OmittedPaths; "omitted_paths")]
#[test_case::test_case(PermissionPathScenario::DeniedReads; "denied_reads")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_permission_paths_follow_selected_model(
    scenario: PermissionPathScenario,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    if matches!(scenario, PermissionPathScenario::DeniedReads) {
        core_test_support::skip_if_target_windows!(
            Ok(()),
            "Windows restricted-token sandbox cannot enforce deny-read policies"
        );
    }
    let requests =
        super::permissions_messages::catalog_permission_paths_model_change_requests(scenario)
            .await?;
    let mut bodies = requests
        .iter()
        .map(core_test_support::responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    // Keep the complete history, but collapse the large platform-specific fixture path lists
    // before snapshot hashing. The helper verifies selected roots, denial facts, and omission.
    let roots = regex_lite::Regex::new(r"(?m)^(Model [AB] roots: ).*$")?;
    let filesystem = regex_lite::Regex::new(r"<filesystem>.*</filesystem>")?;
    for body in &mut bodies {
        for item in body["input"].as_array_mut().expect("request input") {
            for content in item["content"].as_array_mut().into_iter().flatten() {
                if let Some(text) = content["text"].as_str() {
                    let text = roots.replace_all(text, "${1}<BOUNDED_ROOT_LIST>.");
                    content["text"] = filesystem
                        .replace_all(
                            &text,
                            "<filesystem><LARGE_PERMISSION_PATH_FIXTURE/></filesystem>",
                        )
                        .into_owned()
                        .into();
                }
            }
        }
    }
    let entries = bodies.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
    let (snapshot_name, description) = match scenario {
        PermissionPathScenario::OmittedPaths => (
            "catalog_writable_roots_follow_selected_model",
            "Catalog root and omitted-path wording follows the selected model, appending changed permissions once while preserving prior input and the mandatory omission warning.",
        ),
        PermissionPathScenario::DeniedReads => (
            "catalog_denied_reads_follow_selected_model",
            "Catalog denied-read wording follows the selected model, appending changed permissions once while preserving prior input, denial facts, and mandatory policy warnings.",
        ),
    };
    insta::assert_snapshot!(
        snapshot_name,
        context_snapshot::format_context_snapshot(
            description,
            &entries,
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

fn compaction_chunk(
    gate: Option<oneshot::Receiver<()>>,
    events: Vec<serde_json::Value>,
) -> StreamingSseChunk {
    StreamingSseChunk {
        gate,
        body: sse(events),
    }
}

fn compaction_output(value: &str) -> serde_json::Value {
    json!({"type": "response.output_item.done", "item": {
        "type": "compaction", "encrypted_content": value
    }})
}

async fn async_compaction_test(
    builder: TestCodexBuilder,
    responses_uri: &str,
    features: Vec<Feature>,
    environment: TestEnv,
    configure: impl Fn(&mut Config) + Send + Sync + 'static,
) -> Result<(wiremock::MockServer, TestCodex)> {
    let config_server = start_mock_server().await;
    let base_url = format!("{responses_uri}/v1");
    let test = builder
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.model_provider.base_url = Some(base_url);
            config.model_context_window = Some(100_000);
            for feature in features {
                config
                    .features
                    .enable(feature)
                    .expect("enable scenario feature");
            }
            config
                .features
                .enable(Feature::AsyncCompaction)
                .expect("enable async compaction");
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .expect("capture raw requests");
            configure(config);
        })
        .with_model("gpt-6-astra")
        .build_with_environment(&config_server, environment)
        .await?;
    Ok((config_server, test))
}

/// Pending image checks for optional compaction do not delay foreground turn completion.
/// Its request still replaces files that expire after the sampling request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_compaction_image_checks_do_not_block_turn_completion() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let barrier = Arc::new(tokio::sync::Barrier::new(/*n*/ 2));
    let image_store = Arc::new(RecordingFileAttachmentStore {
        resolve_barrier: Some(Arc::clone(&barrier)),
        ..Default::default()
    });
    let (release_sampling, sampling_gate) = oneshot::channel();
    let (streaming, _completions) = start_streaming_sse_server(vec![
        vec![compaction_chunk(
            Some(sampling_gate),
            vec![
                ev_assistant_message("answer", "I examined the image."),
                ev_completed_with_tokens("answer", /*total_tokens*/ 70_000),
            ],
        )],
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                compaction_output("IMAGE_CHECKPOINT"),
                ev_completed_with_tokens("compact", /*total_tokens*/ 3_000),
            ],
        )],
    ])
    .await;
    let config_server = start_mock_server().await;
    let base_url = format!("{}/v1", streaming.uri());
    let test = test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_image_store(image_store.clone())
        .with_request_country(RequestCountry::from_iso_code("DE")?)
        .with_config(move |config| {
            configure_scenario_catalog(config);
            config.model_provider.base_url = Some(base_url);
            config.model_context_window = Some(100_000);
            config.features.enable(Feature::AsyncCompaction).unwrap();
            config
                .features
                .disable(Feature::EnableRequestCompression)
                .unwrap();
        })
        .with_model("gpt-6-astra")
        .build_with_auto_env(&config_server)
        .await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            text("Describe this image."),
            UserInput::Image {
                image: ImageReference::File {
                    file_id: "file_expiring".to_string(),
                },
                detail: Some(ImageDetail::High),
            },
        ]))
        .await?;
    let turn_id = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await;
    // Release the sampling lookup, then expire the file before its response finishes.
    barrier.wait().await;
    streaming.wait_for_request_count(/*count*/ 1).await;
    let (reply, outcome) = oneshot::channel();
    test.codex
        .submit(Op::TurnSettings {
            turn_id,
            update: TurnSettingsUpdate {
                request_country: Some(RequestCountry::from_iso_code("US").unwrap()),
                ..Default::default()
            },
            reply,
        })
        .await?;
    assert_eq!(outcome.await?, TurnSettingsUpdateOutcome::Applied);
    image_store
        .resolve_errors
        .lock()
        .expect("resolve errors lock")
        .insert(
            "file_expiring".to_string(),
            AttachmentStoreErrorKind::NotFound,
        );
    release_sampling.send(()).expect("finish sampling");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(streaming.requests().await.len(), 1);

    test.codex
        .update_thread_settings(codex_protocol::protocol::ThreadSettingsOverrides {
            request_country: Some(RequestCountry::from_iso_code("JP").unwrap()),
            ..Default::default()
        })
        .await?;
    // The turn completed without releasing the optional compaction lookup.
    barrier.wait().await;
    tokio::time::timeout(
        Duration::from_secs(/*secs*/ 20),
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice::<serde_json::Value>(body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(requests.len(), 2);
    // Compaction keeps the sampling step's country despite live and future settings updates.
    assert_eq!(
        requests
            .iter()
            .map(|request| request.get("request_country"))
            .collect::<Vec<_>>(),
        vec![
            Some(&serde_json::json!("DE")),
            Some(&serde_json::json!("DE"))
        ]
    );
    assert_eq!(
        *image_store.resolves.lock().expect("resolves lock"),
        HashMap::from([("file_expiring".to_string(), 2)])
    );
    assert!(requests[0]["input"].to_string().contains("file_expiring"));
    assert!(
        requests[1]["input"]
            .to_string()
            .contains("[image unavailable]")
    );
    assert!(!requests[1]["input"].to_string().contains("file_expiring"));
    test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum LiveSuffix {
    User,
    Tool,
    RetainedTool,
    OverBudgetRetainedTool,
}

#[test_case::test_case(LiveSuffix::User; "newer user")]
#[test_case::test_case(LiveSuffix::Tool; "only assistant and tools")]
#[test_case::test_case(LiveSuffix::RetainedTool; "retained standalone output")]
#[test_case::test_case(LiveSuffix::OverBudgetRetainedTool; "ready adoption still over budget")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_async_compaction_keeps_work_added_after_its_snapshot(
    suffix: LiveSuffix,
) -> Result<()> {
    use codex_protocol::config_types::CollaborationMode;
    use codex_protocol::config_types::ModeKind;
    use codex_protocol::config_types::Settings;
    use codex_protocol::protocol::ThreadSettingsOverrides;
    use core_test_support::responses::ev_completed_with_tokens;

    skip_if_no_network!(Ok(()));
    let over_budget = matches!(suffix, LiveSuffix::OverBudgetRetainedTool);
    let retained_output = if over_budget {
        format!("delegated work {}", "x ".repeat(12_000))
    } else {
        "delegated work".to_string()
    };
    let (release_background, background_gate) = oneshot::channel();
    let (release_foreground, foreground_gate) = oneshot::channel();
    let mut responses = vec![
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                ev_assistant_message("draft", "I drafted the launch notes."),
                ev_completed_with_tokens(
                    "draft-response",
                    /*total_tokens*/ if over_budget { 2_000 } else { 70_000 },
                ),
            ],
        )],
        vec![compaction_chunk(
            Some(background_gate),
            vec![
                compaction_output("ASYNC_LAUNCH_CHECKPOINT"),
                ev_completed_with_tokens("compact-response", /*total_tokens*/ 3_000),
            ],
        )],
        vec![
            compaction_chunk(
                /*gate*/ None,
                vec![
                    ev_response_created("team-response"),
                    ev_assistant_message("team-check", "I will check who is available."),
                ],
            ),
            compaction_chunk(
                Some(foreground_gate),
                vec![
                    ev_function_call_with_namespace("team", "collaboration", "list_agents", "{}"),
                    ev_completed_with_tokens(
                        "team-response",
                        /*total_tokens*/ if over_budget { 9_000 } else { 75_000 },
                    ),
                ],
            ),
        ],
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                ev_assistant_message("answer", "I can finish the notes myself."),
                ev_completed_with_tokens(
                    "answer-response",
                    /*total_tokens*/ if over_budget { 10 } else { 3_000 },
                ),
            ],
        )],
    ];
    if over_budget {
        responses.insert(
            3,
            vec![compaction_chunk(
                /*gate*/ None,
                vec![
                    compaction_output("SYNC"),
                    ev_completed_with_tokens("sync", /*total_tokens*/ 3_000),
                ],
            )],
        );
    }
    let (streaming, _completions) = start_streaming_sse_server(responses).await;
    let features = match suffix {
        LiveSuffix::User => vec![Feature::IncrementalTools],
        LiveSuffix::Tool => vec![],
        LiveSuffix::RetainedTool | LiveSuffix::OverBudgetRetainedTool => {
            vec![Feature::RetainClientToolOutputs]
        }
    };
    let reminders = Arc::new(budget_context::PrefixBudgetReminders {
        remaining: 400.into(),
    });
    let mut builder = test_codex();
    if matches!(suffix, LiveSuffix::User) {
        let mut extensions = ExtensionRegistryBuilder::new();
        extensions.prompt_contributor(reminders.clone());
        builder = builder.with_extensions(Arc::new(extensions.build()));
    }
    let (_config_server, test) = async_compaction_test(
        builder,
        streaming.uri(),
        features,
        test_env().await?,
        move |config| {
            if over_budget {
                config.async_compaction_threshold_percent = 1;
                config.model_auto_compact_token_limit = Some(5_000);
            }
        },
    )
    .await?;
    test.codex.ensure_rollout_materialized().await;
    let compaction_event = |event: &EventMsg| match event {
        EventMsg::ItemStarted(event) if matches!(event.item, TurnItem::ContextCompaction(_)) => {
            Some(("started", event.item.id()))
        }
        EventMsg::ItemCompleted(event) if matches!(event.item, TurnItem::ContextCompaction(_)) => {
            Some(("completed", event.item.id()))
        }
        _ => None,
    };

    test.submit_text_turn("Draft the launch notes.").await?;
    let timeout = Duration::from_secs(/*secs*/ 20);
    tokio::time::timeout(timeout, streaming.wait_for_request_count(/*count*/ 2)).await?;
    let next_input = if matches!(suffix, LiveSuffix::User) {
        reminders
            .remaining
            .store(350, std::sync::atomic::Ordering::SeqCst);
        TurnInputRequest::user_input(vec![text("Check who can finish the notes.")])
    } else {
        let item = serde_json::from_value(json!({
            "type": "function_call_output",
            "name": "send_message_to_thread",
            "namespace": "codex_app",
            "output": retained_output,
        }))?;
        TurnInputRequest::new(
            if matches!(
                suffix,
                LiveSuffix::RetainedTool | LiveSuffix::OverBudgetRetainedTool
            ) {
                TurnInput::AnnotatedResponseItem(
                    codex_protocol::turn_input::AnnotatedResponseItem {
                        item,
                        annotations: codex_protocol::turn_input::ResponseItemAnnotations {
                            retain: true,
                        },
                    },
                )
            } else {
                TurnInput::ResponseItem(item)
            },
        )
    };
    test.codex
        .start_or_steer_turn(next_input.with_thread_settings(ThreadSettingsOverrides {
            collaboration_mode: Some(CollaborationMode {
                mode: ModeKind::Plan,
                settings: Settings {
                    model: "gpt-6-astra".to_string(),
                    reasoning_effort: None,
                    developer_instructions: Some(
                        "Plan Mode: prepare a plan before making changes.".to_string(),
                    ),
                },
            }),
            ..Default::default()
        }))
        .await?;
    tokio::time::timeout(timeout, streaming.wait_for_request_count(/*count*/ 3)).await?;
    wait_for_event(&test.codex, |event| {
        assert_eq!(compaction_event(event), None);
        matches!(event, EventMsg::ItemCompleted(event)
        if matches!(&event.item, TurnItem::AgentMessage(message) if message.id == "team-check"))
    })
    .await;
    release_background
        .send(())
        .expect("release background compaction");
    // Wait for client publication while foreground work is gated, keeping adoption optional.
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    reminders
        .remaining
        .store(325, std::sync::atomic::Ordering::SeqCst);
    release_foreground
        .send(())
        .expect("release foreground work");
    let mut compaction_events = Vec::new();
    wait_for_event(&test.codex, |event| {
        compaction_events.extend(compaction_event(event));
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    assert_eq!(compaction_events.len(), if over_budget { 4 } else { 2 });
    const EVENTS_PER_COMPACTION: usize = 2;
    for pair in compaction_events.as_chunks::<EVENTS_PER_COMPACTION>().0 {
        assert_eq!((pair[0].0, pair[1].0), ("started", "completed"));
        assert_eq!(pair[0].1, pair[1].1);
    }
    if over_budget {
        assert_ne!(compaction_events[0].1, compaction_events[2].1);
    }

    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice::<serde_json::Value>(body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(requests.len(), if over_budget { 5 } else { 4 });
    if over_budget {
        let continuation = requests[4]["input"].as_array().expect("continuation input");
        assert!(
            continuation
                .iter()
                .any(|item| item["encrypted_content"] == "SYNC")
        );
        assert!(
            continuation
                .iter()
                .any(|item| item["output"] == retained_output)
        );
    }
    let history = test
        .codex
        .load_history(/*include_archived*/ false)
        .await?
        .items;
    assert!(history.windows(2).any(|items| matches!(items,
        [RolloutItem::Compacted(_), RolloutItem::WorldState(baseline)]
        if baseline.full && baseline.state["collaboration_mode"]["mode"] == "plan"
            && !baseline.state.contains_key("cutoff_budget")
            && !baseline.state.contains_key("install_budget")
    )));
    let input = requests[3]["input"].as_array().expect("request input");
    // The full snapshot normalizes mode text; check the cutoff and later update explicitly.
    let position = |text: &str| {
        let positions = input
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.to_string().contains(text).then_some(i))
            .collect::<Vec<_>>();
        assert_eq!(positions.len(), 1, "{text}");
        positions[0]
    };
    let permissions = position("<permissions instructions>");
    let draft = position("Draft the launch notes.");
    let compaction = position("ASYNC_LAUNCH_CHECKPOINT");
    let plan = position("Plan Mode");
    if matches!(suffix, LiveSuffix::User) {
        let user = position("Check who can finish the notes.");
        assert!(
            draft < compaction && compaction < permissions && permissions < plan && plan < user
        );
        let entries = requests.iter().map(SnapshotEntry::body).collect::<Vec<_>>();
        insta::assert_snapshot!(
            "astra_async_compaction_with_live_suffix",
            context_snapshot::format_context_snapshot(
                "Astra compacts a completed launch-notes turn in the background. The user switches to Plan mode and the host changes which budget reminder opts out of full context. Adoption keeps the live suffix and refreshes both reminders after the tool output.",
                &entries,
                &ContextSnapshotOptions::default().rewrite_known_segments(),
            )
        );
    } else {
        let tool = position("delegated work");
        if matches!(
            suffix,
            LiveSuffix::RetainedTool | LiveSuffix::OverBudgetRetainedTool
        ) {
            assert!(
                draft < compaction && compaction < permissions && permissions < plan && plan < tool
            );
        } else {
            assert!(permissions < draft && draft < compaction && compaction < plan && plan < tool);
        }
        let assistant = position("I will check who is available.");
        let call = input
            .iter()
            .position(|item| item["type"] == "function_call" && item["call_id"] == "team")
            .expect("retained tool call");
        let output = input
            .iter()
            .position(|item| item["type"] == "function_call_output" && item["call_id"] == "team")
            .expect("retained tool output");
        assert!(tool < assistant && assistant < call && call < output);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ExecCatalogRefresh {
    Hybrid,
    Metadata,
}

#[test_case::test_case(ExecCatalogRefresh::Hybrid; "hybrid mode")]
#[test_case::test_case(ExecCatalogRefresh::Metadata; "exec metadata refresh")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn astra_async_compaction_preserves_exec_catalog(change: ExecCatalogRefresh) -> Result<()> {
    use codex_models_manager::manager::RefreshStrategy;
    use core_test_support::responses::mount_models_once_with_etag;

    skip_if_no_network!(Ok(()));
    let (release_background, background_gate) = oneshot::channel();
    let (release_foreground, foreground_gate) = oneshot::channel();
    let (streaming, _completions) = start_streaming_sse_server(vec![
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                ev_assistant_message("draft", "I drafted the launch notes."),
                ev_completed_with_tokens("draft-response", /*total_tokens*/ 70_000),
            ],
        )],
        vec![compaction_chunk(
            Some(background_gate),
            vec![
                compaction_output("ASYNC_LAUNCH_CHECKPOINT"),
                ev_completed_with_tokens("compact-response", /*total_tokens*/ 3_000),
            ],
        )],
        vec![
            compaction_chunk(
                /*gate*/ None,
                vec![
                    ev_response_created("team-response"),
                    ev_assistant_message("team-check", "I will check who is available."),
                ],
            ),
            compaction_chunk(
                Some(foreground_gate),
                vec![
                    ev_function_call_with_namespace("team", "collaboration", "list_agents", "{}"),
                    ev_completed_with_tokens("team-response", /*total_tokens*/ 75_000),
                ],
            ),
        ],
        vec![compaction_chunk(
            /*gate*/ None,
            vec![
                ev_assistant_message("answer", "I can finish the notes myself."),
                ev_completed_with_tokens("answer-response", /*total_tokens*/ 3_000),
            ],
        )],
    ])
    .await;
    let model_server = wiremock::MockServer::start().await;
    let mut catalog = bundled_models_response()?;
    let model = catalog
        .models
        .iter_mut()
        .find(|model| model.slug == "gpt-6-astra")
        .expect("bundled Astra model");
    model.tool_mode = Some(ToolMode::CodeModeOnly);
    model.supports_image_detail_original = false;
    mount_models_once_with_etag(&model_server, catalog.clone(), "\"exec-mode-v1\"").await;
    let model_catalog_url = format!("{}/models", model_server.uri());
    let (_config_server, test) = async_compaction_test(
        test_codex(),
        streaming.uri(),
        vec![
            Feature::IncrementalTools,
            Feature::IncrementalExecTools,
            Feature::ViewImage,
        ],
        test_env().await?,
        move |config| {
            config
                .features
                .disable(Feature::UnifiedImageBudget)
                .expect("use the model's image detail capability");
            config.model_catalog = None;
            config.model_provider.model_catalog_url = Some(model_catalog_url.clone().into());
            config.code_mode.disable_in_process_fallback = true;
        },
    )
    .await?;
    test.codex.ensure_rollout_materialized().await;

    test.submit_text_turn("Draft the launch notes.").await?;
    let timeout = Duration::from_secs(/*secs*/ 20);
    tokio::time::timeout(timeout, streaming.wait_for_request_count(/*count*/ 2)).await?;
    // Refresh the same model while the prepared result is still pending.
    let model = catalog
        .models
        .iter_mut()
        .find(|model| model.slug == "gpt-6-astra")
        .expect("bundled Astra model");
    match change {
        ExecCatalogRefresh::Hybrid => model.tool_mode = Some(ToolMode::CodeMode),
        ExecCatalogRefresh::Metadata => {
            model.supports_image_detail_original = true;
            let messages = model
                .model_messages
                .get_or_insert_default()
                .tools
                .get_or_insert_default()
                .code_mode
                .get_or_insert_default();
            messages.exec.get_or_insert_default().description =
                Some("Previous exec instructions.".to_string());
            messages.mcp_typescript_preamble = Some("type PreviousResult = string;".to_string());
        }
    }
    mount_models_once_with_etag(&model_server, catalog.clone(), "\"exec-mode-v2\"").await;
    test.thread_manager
        .get_models_manager()
        .list_models(
            RefreshStrategy::Online,
            codex_core::test_support::default_http_client_factory(),
        )
        .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![text(
            "Check who can finish the notes.",
        )]))
        .await?;
    tokio::time::timeout(timeout, streaming.wait_for_request_count(/*count*/ 3)).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ItemCompleted(event)
        if matches!(&event.item, TurnItem::AgentMessage(message) if message.id == "team-check"))
    })
    .await;
    release_background
        .send(())
        .expect("release background compaction");
    // Keep foreground work gated until the prepared result is available for optional adoption.
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    release_foreground
        .send(())
        .expect("release foreground work");
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice::<serde_json::Value>(body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(requests.len(), 4);
    let history = test
        .codex
        .load_history(/*include_archived*/ false)
        .await?
        .items;
    let input = requests[3]["input"].as_array().expect("request input");
    let compaction = input
        .iter()
        .position(|item| item["encrypted_content"] == "ASYNC_LAUNCH_CHECKPOINT")
        .expect("prepared summary was adopted");
    let user = input
        .iter()
        .position(|item| {
            item["role"] == "user"
                && item["content"][0]["text"] == "Check who can finish the notes."
        })
        .expect("retained user message");
    let assistant = input
        .iter()
        .position(|item| {
            item["role"] == "assistant"
                && item["content"][0]["text"] == "I will check who is available."
        })
        .expect("retained assistant message");
    let call = input
        .iter()
        .position(|item| item["type"] == "function_call" && item["call_id"] == "team")
        .expect("retained tool call");
    let output = input
        .iter()
        .position(|item| item["type"] == "function_call_output" && item["call_id"] == "team")
        .expect("retained tool output");
    assert!(user < assistant && assistant < call && call < output);
    let [before_adoption, after_adoption] = [&requests[2], &requests[3]].map(|request| {
        request["input"]
            .as_array()
            .expect("request input")
            .iter()
            .filter(|item| item["type"] == "additional_tools")
            .map(|item| item["tools"].clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(after_adoption, before_adoption);
    let (exec_positions, exec_declarations): (Vec<_>, Vec<_>) = input
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            core_test_support::responses::namespace_child_tool(item, "functions", "exec")
                .map(|declaration| (index, declaration))
        })
        .unzip();
    let (adoption_index, adopted) = history
        .windows(2)
        .enumerate()
        .find_map(|(index, pair)| match pair {
            [RolloutItem::Compacted(_), RolloutItem::WorldState(baseline)] if baseline.full => {
                Some((index, &baseline.state["top_level_tools"]))
            }
            _ => None,
        })
        .expect("adopted full checkpoint");
    let changed_hashes: &[&str] = match change {
        ExecCatalogRefresh::Hybrid => &["/functions.exec"],
        ExecCatalogRefresh::Metadata => &["/tools/functions.exec", "/exec/Tool: tools.view_image"],
    };
    for path in changed_hashes {
        let live = history[..adoption_index]
            .iter()
            .rev()
            .find_map(|item| match item {
                RolloutItem::WorldState(patch) if !patch.full => {
                    patch.state.get("top_level_tools")?.pointer(path)
                }
                _ => None,
            })
            .and_then(serde_json::Value::as_str)
            .expect("live exec update before adoption");
        assert_eq!(
            adopted.pointer(path).and_then(serde_json::Value::as_str),
            Some(live),
            "{path}"
        );
    }
    if matches!(change, ExecCatalogRefresh::Metadata) {
        let initial_exec = requests[0]["input"]
            .as_array()
            .expect("initial input")
            .iter()
            .find_map(|item| {
                core_test_support::responses::namespace_child_tool(item, "functions", "exec")
            })
            .expect("initial exec declaration");
        let live_exec = requests[2]["input"]
            .as_array()
            .expect("input before adoption")
            .iter()
            .rev()
            .find_map(|item| {
                core_test_support::responses::namespace_child_tool(item, "functions", "exec")
            })
            .expect("full exec refresh during background compaction");
        let live_description = live_exec["description"].as_str().expect("exec description");
        assert!(live_description.starts_with("Previous exec instructions."));
        assert!(
            live_description
                .split_once("### `view_image`\n")
                .and_then(|(_, tool)| tool.split("\n### ").next())
                .is_some_and(|tool| tool.contains("detail?: \"high\" | \"original\""))
        );
        assert_eq!(exec_declarations, vec![initial_exec, live_exec]);
        assert!(
            exec_positions[0] < compaction
                && compaction < exec_positions[1]
                && exec_positions[1] < user
        );
        return Ok(());
    }
    assert_eq!(exec_declarations.len(), 2);
    assert_ne!(exec_declarations[0], exec_declarations[1]);
    assert!(
        exec_positions[0] < compaction
            && compaction < exec_positions[1]
            && exec_positions[1] < user
    );
    Ok(())
}

#[derive(PartialEq)]
enum PendingCompactionOutcome {
    Absent,
    Success,
    SuccessOverBudget,
    StaleSuccess,
    Failure,
    ReadyFailure,
    Interrupted,
}

#[test_case::test_case(PendingCompactionOutcome::Success, CompactionTrigger::Auto; "auto uses pending result")]
#[test_case::test_case(PendingCompactionOutcome::Failure, CompactionTrigger::Auto; "auto falls back after failure")]
#[test_case::test_case(PendingCompactionOutcome::ReadyFailure, CompactionTrigger::Auto; "auto falls back after failure before checkpoint")]
#[test_case::test_case(PendingCompactionOutcome::StaleSuccess, CompactionTrigger::Auto; "auto falls back after account changes")]
#[test_case::test_case(PendingCompactionOutcome::Interrupted, CompactionTrigger::Auto; "auto can be interrupted")]
#[test_case::test_case(PendingCompactionOutcome::Absent, CompactionTrigger::Manual; "manual without background")]
#[test_case::test_case(PendingCompactionOutcome::Success, CompactionTrigger::Manual; "manual uses pending result")]
#[test_case::test_case(PendingCompactionOutcome::Failure, CompactionTrigger::Manual; "manual falls back after failure")]
#[test_case::test_case(PendingCompactionOutcome::StaleSuccess, CompactionTrigger::Manual; "manual falls back after account changes")]
#[test_case::test_case(PendingCompactionOutcome::Interrupted, CompactionTrigger::Manual; "manual can be interrupted")]
#[test_case::test_case(PendingCompactionOutcome::SuccessOverBudget, CompactionTrigger::Auto; "pending adoption still over budget")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_compaction_reuses_pending_work(
    outcome: PendingCompactionOutcome,
    trigger: CompactionTrigger,
) -> Result<()> {
    use super::rollout_budget::HostAccounting;

    const BACKGROUND_TOKENS: i64 = 3_001;

    skip_if_no_network!(Ok(()));
    let over_budget = match outcome {
        PendingCompactionOutcome::SuccessOverBudget => true,
        _ => false,
    };
    let retained_output = format!("LATE_OUTPUT {}", "x ".repeat(12_000));
    let manual = matches!(trigger, CompactionTrigger::Manual);
    let has_background = outcome != PendingCompactionOutcome::Absent;
    let seed_tokens = if over_budget {
        2_000
    } else if has_background {
        70_000
    } else {
        10_000
    };
    let valid_output = !matches!(
        outcome,
        PendingCompactionOutcome::Failure | PendingCompactionOutcome::ReadyFailure
    );
    let succeeds = !matches!(
        outcome,
        PendingCompactionOutcome::Absent
            | PendingCompactionOutcome::SuccessOverBudget
            | PendingCompactionOutcome::Failure
            | PendingCompactionOutcome::ReadyFailure
            | PendingCompactionOutcome::StaleSuccess
    );
    let response = |id, event, tokens| vec![event, ev_completed_with_tokens(id, tokens)];
    let immediate = |events| vec![compaction_chunk(/*gate*/ None, events)];
    let (release_background, background_gate) = oneshot::channel();
    let mut responses = vec![immediate(response(
        "seed",
        ev_assistant_message("seed", "seed"),
        seed_tokens,
    ))];
    if has_background {
        responses.push(vec![compaction_chunk(
            Some(background_gate),
            response(
                "background",
                if valid_output {
                    compaction_output("ASYNC")
                } else {
                    ev_assistant_message("invalid", "missing compaction output")
                },
                BACKGROUND_TOKENS,
            ),
        )]);
    }
    if !manual {
        responses.push(immediate(response(
            "second",
            ev_function_call_with_namespace("team", "collaboration", "list_agents", "{}"),
            /*tokens*/ if over_budget { 9_000 } else { 91_000 },
        )));
    }
    if !succeeds {
        responses.push(immediate(response(
            "sync",
            compaction_output("SYNC"),
            /*tokens*/ 3_000,
        )));
    }
    responses.push(immediate(response(
        "continuation",
        ev_assistant_message("continuation", "continuation"),
        /*tokens*/ if over_budget { 10 } else { 3_000 },
    )));
    let (streaming, mut completions) = start_streaming_sse_server(responses).await;
    let accounting =
        (outcome == PendingCompactionOutcome::Success).then(|| Arc::new(HostAccounting::default()));
    let mut builder = test_codex();
    let observe_attempts = outcome == PendingCompactionOutcome::Success && !manual;
    let timeout = Duration::from_secs(/*secs*/ 20);
    let post_started = Arc::new(tokio::sync::Notify::new());
    let (release_post, wait_for_release) = std::sync::mpsc::channel();
    let (record, recorded) = std::sync::mpsc::channel();
    // The harness owns the loopback MCP server. Hook inputs and waits do not
    // depend on a shell or filesystem shared with the tool environment.
    let _hook_server = if observe_attempts {
        let server = start_mock_server().await;
        core_test_support::hooks::mount_hook_mcp(
            &server,
            "compaction-observer",
            &["pre", "post"],
            {
                let started = Arc::clone(&post_started);
                let release = std::sync::Mutex::new(wait_for_release);
                move |params| {
                    record.send(params.clone()).expect("record hook call");
                    if observe_attempts
                        && params["name"] == "post"
                        && params["arguments"]["kind"] == "background_compaction"
                    {
                        started.notify_one();
                        release
                            .lock()
                            .expect("post-hook gate")
                            .recv_timeout(timeout)
                            .expect("release background post-hook");
                    }
                    json!({"content": []})
                }
            },
        )
        .await;
        let url = format!("{}/repl", server.uri());
        builder = builder.with_pre_build_hook(move |home| {
            let hook = |tool, input| json!([{"hooks": [{
                "type": "mcp_tool", "server": "compaction-observer", "tool": tool, "input": input
            }]}]);
            let hooks = json!({
                "PreModelRequest": hook("pre", json!({"kind": "${kind}", "request_id": "${request_id}"})),
                "PostModelRequest": hook("post", json!({"kind": "${kind}", "request_id": "${request_id}", "response_id": "${response_id}", "token_usage": "${token_usage}"})),
            });
            let config = json!({"hooks": hooks, "mcp_servers": {"compaction-observer": {
                "url": url, "environment_id": super::rmcp_client::remote_aware_environment_id()
            }}});
            std::fs::write(home.join("config.toml"), toml::to_string(&config).expect("serialize hook config"))
                .expect("install compaction hooks");
        });
        Some(server)
    } else {
        None
    };
    if let Some(accounting) = &accounting {
        let mut extensions = ExtensionRegistryBuilder::new();
        extensions.thread_lifecycle_contributor(accounting.clone());
        builder = builder.with_extensions(Arc::new(extensions.build()));
    }
    let env = test_env().await?;
    let (_config_server, test) = async_compaction_test(
        builder,
        streaming.uri(),
        if over_budget {
            vec![Feature::RetainClientToolOutputs]
        } else {
            vec![]
        },
        env,
        move |config| {
            if observe_attempts {
                config.response_process_mode =
                    codex_config::config_toml::ResponseProcessMode::AfterCompleteResponse;
                core_test_support::hooks::trust_discovered_hooks(config);
            }
            if over_budget {
                config.async_compaction_threshold_percent = 1;
                config.model_auto_compact_token_limit = Some(5_000);
            }
        },
    )
    .await?;
    test.codex.ensure_rollout_materialized().await;
    test.submit_text_turn("first").await?;
    if has_background {
        tokio::time::timeout(timeout, streaming.wait_for_request_count(/*count*/ 2)).await?;
    }
    let release_background = if outcome == PendingCompactionOutcome::ReadyFailure {
        release_background
            .send(())
            .expect("fail background compaction before the next checkpoint");
        // The client must observe the failure before take_ready polls the closed receiver.
        tokio::time::timeout(
            timeout,
            test.codex.wait_for_background_compaction_for_test(),
        )
        .await?;
        None
    } else {
        Some(release_background)
    };
    if manual {
        test.codex.submit(Op::Compact).await?;
    } else if over_budget {
        test.codex.start_or_steer_turn(TurnInputRequest::new(TurnInput::AnnotatedResponseItem(
            codex_protocol::turn_input::AnnotatedResponseItem {
                item: serde_json::from_value(json!({"type": "function_call_output", "name": "send_message_to_thread", "namespace": "codex_app", "output": retained_output}))?,
                annotations: codex_protocol::turn_input::ResponseItemAnnotations { retain: true },
            },
        ))).await?;
    } else {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![text("newer")]))
            .await?;
    }
    let started = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ItemStarted(event)
            if matches!(event.item, TurnItem::ContextCompaction(_)))
    })
    .await;
    if has_background && outcome != PendingCompactionOutcome::ReadyFailure {
        assert_eq!(streaming.requests().await.len(), if manual { 2 } else { 3 });
    }
    if outcome == PendingCompactionOutcome::Interrupted {
        test.codex.submit(Op::Interrupt).await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnAborted(_))
        })
        .await;
        release_background
            .expect("pending background compaction")
            .send(())
            .expect("release unused result");
        completions.remove(1).await?;
        test.codex.shutdown_and_wait().await?;
        assert_eq!(streaming.requests().await.len(), if manual { 2 } else { 3 });
        return Ok(());
    }
    if outcome == PendingCompactionOutcome::StaleSuccess {
        let auth = test.thread_manager.auth_manager();
        let mut tokens = auth.auth_cached().expect("test auth").get_token_data()?;
        tokens.id_token.raw_jwt = "e30.e30.signature".to_string();
        tokens.account_id = Some("second-account".to_string());
        tokens.access_token = "second-account-token".to_string();
        std::fs::write(
            test.home.path().join("auth.json"),
            serde_json::to_vec(
                &json!({"auth_mode":"chatgpt", "tokens":tokens, "last_refresh":chrono::Utc::now()}),
            )?,
        )?;
        auth.reload().await;
    }
    if has_background && let Some(release_background) = release_background {
        release_background.send(()).expect("release pending result");
    }
    if observe_attempts {
        tokio::time::timeout(timeout, post_started.notified()).await?;
        // The collector bills a background terminal event before returning its
        // candidate. A blocked post-hook must still hold that event.
        let billed_while_held = accounting
            .as_ref()
            .expect("successful background attempt")
            .reports
            .lock()
            .expect("usage reports")
            .iter()
            .any(|report| {
                report
                    .usage
                    .as_ref()
                    .is_some_and(|usage| usage.total_tokens == BACKGROUND_TOKENS)
            });
        release_post.send(()).expect("release the compaction hook");
        assert!(
            !billed_while_held,
            "background usage reached the collector before its post-hook finished"
        );
    }
    let EventMsg::ItemStarted(started) = started else {
        unreachable!();
    };
    let mut starts = vec![started.item.id()];
    let mut completed = Vec::new();
    wait_for_event(&test.codex, |event| {
        if let EventMsg::ItemStarted(event) = event
            && matches!(event.item, TurnItem::ContextCompaction(_))
        {
            starts.push(event.item.id());
        }
        if let EventMsg::ItemCompleted(event) = event
            && matches!(event.item, TurnItem::ContextCompaction(_))
        {
            completed.push(event.item.id());
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(completed, starts);
    assert_eq!(starts.len(), if over_budget { 2 } else { 1 });
    assert_eq!(starts.iter().collect::<HashSet<_>>().len(), starts.len());
    tokio::time::timeout(
        timeout,
        test.codex.wait_for_background_compaction_for_test(),
    )
    .await?;
    if manual {
        test.submit_text_turn("after manual compaction").await?;
    }

    let history = test.codex.load_history(/*include_archived*/ false).await?;
    let usage = |id| {
        history
            .items
            .iter()
            .find_map(|item| match item {
                RolloutItem::TokenUsageRecord(record) if record.response_id == id => Some(record),
                _ => None,
            })
            .expect("persisted usage")
    };
    assert!(history.items.iter().all(|item| !matches!(item,
        RolloutItem::TokenUsageRecord(record) if record.response_id == "background"
    )));
    if let Some(accounting) = accounting {
        let reports = accounting.reports.lock().expect("usage reports");
        let charged_turns: Vec<_> = reports
            .iter()
            .filter(|report| {
                report
                    .usage
                    .as_ref()
                    .is_some_and(|usage| usage.total_tokens == BACKGROUND_TOKENS)
            })
            .map(|report| &report.turn_id)
            .collect();
        assert_eq!(charged_turns, [&usage("seed").turn_id]);
    }
    let continuation = usage("continuation");
    if observe_attempts {
        let calls: Vec<_> = recorded.try_iter().collect();
        let compactions = |tool: &str| {
            calls
                .iter()
                .filter(|call| call["name"] == tool)
                .map(|call| &call["arguments"])
                .filter(|input| input["kind"] != "sampling")
                .collect::<Vec<_>>()
        };
        let pre = compactions("pre");
        let post = compactions("post");
        assert_eq!(
            (pre.len(), post.len()),
            (1, 1),
            "adopting the candidate must not run a second attempt"
        );
        let background_id = post[0]["request_id"]
            .as_str()
            .expect("background request ID");
        assert_eq!(pre[0]["request_id"], background_id);
        assert_eq!(pre[0]["kind"], "background_compaction");
        assert_eq!(post[0]["kind"], pre[0]["kind"]);
        assert_eq!(post[0]["response_id"], "background");
        assert_eq!(post[0]["token_usage"]["total_tokens"], BACKGROUND_TOKENS);
        let seed_id = calls
            .iter()
            .map(|call| &call["arguments"])
            .find(|input| input["response_id"] == "seed")
            .and_then(|input| input["request_id"].as_str())
            .expect("ordinary seed request ID");
        assert_ne!(seed_id, background_id);
    }
    assert_eq!(
        (
            continuation.turn_token_usage.total_tokens,
            continuation.thread_token_usage.total_tokens,
        ),
        if over_budget {
            (12_010, 14_010)
        } else if manual {
            (3_000, seed_tokens + if succeeds { 3_000 } else { 6_000 })
        } else if succeeds {
            (94_000, 164_000)
        } else {
            (97_000, 167_000)
        },
    );

    let requests = streaming
        .requests()
        .await
        .iter()
        .map(|body| serde_json::from_slice::<serde_json::Value>(body))
        .collect::<serde_json::Result<Vec<_>>>()?;
    assert_eq!(
        requests.len(),
        (if manual { 2 } else { 3 }) + usize::from(has_background) + usize::from(!succeeds)
    );
    if over_budget {
        for request in &requests[3..] {
            assert!(
                request["input"]
                    .as_array()
                    .expect("compaction or continuation input")
                    .iter()
                    .any(|item| item["output"] == retained_output)
            );
        }
    }
    if manual && !succeeds {
        let foreground = &requests[requests.len() - 2];
        let metadata: serde_json::Value = serde_json::from_str(
            foreground["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("manual foreground metadata"),
        )?;
        assert_eq!(metadata["compaction"]["trigger"], "manual");
        assert_eq!(metadata["compaction"]["reason"], "user_requested");
        assert_eq!(metadata["compaction"]["phase"], "standalone_turn");
    }
    let summaries: Vec<_> = requests.last().expect("continuation")["input"]
        .as_array()
        .expect("foreground input")
        .iter()
        .filter(|item| item["type"] == "compaction")
        .map(|item| &item["encrypted_content"])
        .collect();
    assert_eq!(summaries, [&json!(if succeeds { "ASYNC" } else { "SYNC" })]);
    Ok(())
}

#[tokio::test]
async fn unshared_apps_catalog_across_turns() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let requests =
        super::mcp_tool_cache::apps_requests_during_peer_discovery(/*share*/ false).await?;
    let snapshot = context_snapshot::format_request_history_snapshot(
        "A peer finishes Apps discovery during submit. The thread uses its own catalog on its first and second model requests.",
        &requests,
        &ContextSnapshotOptions::default()
            .rewrite_known_segments()
            .include_request_settings(),
    );
    insta::assert_snapshot!("unshared_apps_catalog_across_turns", snapshot);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn realtime_handoff_preserves_accepted_context() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let requests = super::realtime_conversation::realtime_handoff_history_scenario(
        /*block_prompt*/ false,
    )
    .await?;
    insta::assert_snapshot!(
        "realtime_turn_input_accepted_context",
        context_snapshot::format_request_history_snapshot(
            "A realtime handoff consumes the exact sealed transcript referenced by its durable acceptance.",
            &requests,
            &ContextSnapshotOptions::default().rewrite_known_segments(),
        )
    );
    Ok(())
}

#[test_case::test_case(true, false; "apps_enabled")]
#[test_case::test_case(false, false; "apps_disabled")]
#[test_case::test_case(true, true; "simplified_selection")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_selected_plugin_wording_preserves_capability_policy(
    apps_enabled: bool,
    simplified_selection: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    core_test_support::skip_if_remote!(Ok(()), "plugin MCP fixture uses a host-local executable");
    let server = start_mock_server().await;
    let apps = core_test_support::apps_test_server::AppsTestServer::mount(&server).await?;
    let home = Arc::new(TempDir::new()?);
    write_scenario_capabilities(&home)?;
    let plugin_root = home.path().join("plugins/cache/test/notes/local");
    fs::write(
        plugin_root.join(".mcp.json"),
        json!({"mcpServers": {"notes": {"command": stdio_server_bin()?, "cwd": "."}}}).to_string(),
    )?;
    fs::write(
        plugin_root.join(".app.json"),
        json!({"apps": {"notes_app": {"id": "calendar"}}}).to_string(),
    )?;
    let config_path = home.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            "{}\n[apps.calendar]\nenabled = {apps_enabled}\n",
            fs::read_to_string(&config_path)?
        ),
    )?;
    let test = test_codex()
        .with_model("selected-custom")
        .with_home(home)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(skills_extensions())
        .with_config(move |config| {
            configure_catalog_plugin_scenario(config);
            config.chatgpt_base_url = apps.chatgpt_base_url;
            config
                .features
                .enable(Feature::Apps)
                .expect("enable Apps for selected-plugin scenario");
            config
                .features
                .set_enabled(Feature::SimplifiedSelectionHints, simplified_selection)
                .expect("configure selected-plugin hint mode");
            let catalog = config
                .model_catalog
                .as_mut()
                .expect("scenario model catalog");
            let base = catalog
                .models
                .iter()
                .find(|model| model.slug == "gpt-5.5")
                .expect("bundled scenario base model")
                .clone();
            for (slug, selected) in [
                (
                    "selected-custom",
                    json!({
                        "intro": "Catalog selected {{ plugin_name }}.",
                        "search_tools": "Catalog search for this explicit request.",
                        "skill_namespace": "Catalog skills {{ skill_namespace }}.",
                        "apps": "Catalog apps {{ apps }}.",
                        "mcp_servers": "Catalog MCP {{ mcp_servers }}.",
                        "closing": "Catalog closing.",
                        "omitted": "Catalog omitted.",
                    }),
                ),
                (
                    "selected-fallback",
                    json!({
                        "intro": "Invalid intro without the required name.",
                        "search_tools": "Catalog search from the receiving model.",
                        "skill_namespace": "Invalid {{ unknown }}.",
                        "apps": " \n",
                        "mcp_servers": "{{ mcp_servers }} and {{ mcp_servers }}",
                        "closing": "x".repeat(501),
                        "omitted": null,
                    }),
                ),
            ] {
                let mut model = base.clone();
                model.slug = slug.to_string();
                model.include_plugin_usage_instructions = false;
                model.supports_search_tool = false;
                model.model_messages = Some(
                    serde_json::from_value(json!({"plugins": {"selected": selected}}))
                        .expect("selected-plugin model messages"),
                );
                catalog.models.push(model);
            }
        })
        .build_with_auto_env(&server)
        .await?;
    wait_for_mcp_server(&test.codex, "notes").await?;
    let mock = mount_sse_sequence(
        &server,
        (0..4)
            .map(|i| sse(vec![ev_completed(&format!("selected-{i}"))]))
            .collect(),
    )
    .await;
    test.submit_text_turn("List the available capabilities.")
        .await?;
    for (model, input) in [
        (
            "selected-custom",
            vec![text("Use the selected plugin."), plugin("notes")],
        ),
        (
            "selected-custom",
            vec![text("Continue without a plugin selection.")],
        ),
        (
            "selected-fallback",
            vec![text("Use the selected plugin again."), plugin("notes")],
        ),
    ] {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(input).with_thread_settings(
                codex_protocol::protocol::ThreadSettingsOverrides {
                    model: Some(model.to_string()),
                    ..Default::default()
                },
            ))
            .await?;
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].body_json()["model"], json!("selected-fallback"));
    let selected = requests
        .iter()
        .map(|request| {
            request
                .message_input_texts("developer")
                .into_iter()
                .filter(|text| {
                    text.starts_with("Catalog selected ")
                        || text.starts_with("Capabilities from ")
                        || text.starts_with("The user selected ")
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let custom = if simplified_selection {
        "The user selected the `notes` plugin. Use its available skills and tools to complete this request."
    } else if apps_enabled {
        "Catalog selected notes.\nCatalog search for this explicit request.\nCatalog skills notes.\nCatalog apps `Calendar`.\nCatalog MCP `notes`.\nCatalog closing."
    } else {
        "Catalog selected notes.\nCatalog skills notes.\nCatalog MCP `notes`.\nCatalog closing."
    };
    let fallback = if simplified_selection {
        custom
    } else if apps_enabled {
        concat!(
            "Capabilities from the `notes` plugin:\n",
            "Catalog search from the receiving model.\n",
            "- Skills from this plugin are prefixed with `notes:`.\n",
            "- Apps from this plugin available in this session: `Calendar`.\n",
            "- MCP servers from this plugin available in this session: `notes`.\n",
            "Use these plugin-associated capabilities to help solve the task.",
        )
    } else {
        concat!(
            "Capabilities from the `notes` plugin:\n",
            "- Skills from this plugin are prefixed with `notes:`.\n",
            "- MCP servers from this plugin available in this session: `notes`.\n",
            "Use these plugin-associated capabilities to help solve the task.",
        )
    };
    assert!(
        selected[0].is_empty(),
        "catalog wording must not imply an explicit selection"
    );
    assert_eq!(selected[1], vec![custom]);
    assert_eq!(
        selected[2], selected[1],
        "an implicit follow-up must not repeat the selected-plugin hint"
    );
    assert_eq!(selected[3], vec![custom, fallback]);
    assert!(
        requests[1].body_contains_text("This tool is part of plugin `notes`."),
        "catalog wording must preserve tool provenance"
    );
    for request in &requests {
        assert!(
            !request
                .message_input_texts("user")
                .iter()
                .any(|text| text.contains("Catalog selected notes."))
        );
    }
    insta::assert_snapshot!(
        format!(
            "catalog_selected_plugin_wording_apps_{apps_enabled}_simplified_{simplified_selection}"
        ),
        context_snapshot::format_request_history_snapshot(
            "Selected-plugin wording follows the receiving model while live skills, MCP, App policy, explicit selection eligibility and simplified selection dispatch remain authoritative.",
            &requests,
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_selected_plugin_omission_bounds_runtime_capabilities() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let apps = core_test_support::apps_test_server::AppsTestServer::mount_with_connector_name(
        &server,
        &"Calendar café ".repeat(400),
    )
    .await?;
    let home = Arc::new(TempDir::new()?);
    write_scenario_capabilities(&home)?;
    fs::write(
        home.path().join("plugins/cache/test/notes/local/.app.json"),
        json!({"apps": {"notes_app": {"id": "calendar"}}}).to_string(),
    )?;
    let test = test_codex()
        .with_model("gpt-5.5")
        .with_home(home)
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_extensions(skills_extensions())
        .with_config(move |config| {
            configure_catalog_plugin_scenario(config);
            config.chatgpt_base_url = apps.chatgpt_base_url;
            config.features.enable(Feature::Apps).unwrap();
            config
                .features
                .disable(Feature::SimplifiedSelectionHints)
                .unwrap();
            let model = config
                .model_catalog
                .as_mut()
                .unwrap()
                .models
                .iter_mut()
                .find(|model| model.slug == "gpt-5.5")
                .unwrap();
            model.include_plugin_usage_instructions = false;
            model.model_messages = Some(
                serde_json::from_value(json!({"plugins": {"selected": {
                    "intro": "Catalog selected {{ plugin_name }}.",
                    "apps": "Catalog apps {{ apps }}.",
                    "omitted": "Catalog capability list omitted here.",
                }}}))
                .unwrap(),
            );
        })
        .build_with_auto_env(&server)
        .await?;
    let mock = mount_sse_sequence(&server, vec![sse(vec![ev_completed("bounded-plugin")])]).await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            text("Use the selected plugin."),
            plugin("notes"),
        ]))
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let request = mock.single_request();
    let selected = request
        .message_input_texts("developer")
        .into_iter()
        .filter(|text| text.starts_with("Catalog selected notes."))
        .collect::<Vec<_>>();
    assert_eq!(selected.len(), 1);
    assert!(selected[0].contains("Catalog apps `Calendar café "));
    assert!(selected[0].ends_with("\nCatalog capability list omitted here."));
    assert!(
        selected[0].len() <= 4096,
        "the bound applies after runtime capability substitution"
    );
    insta::assert_snapshot!(
        "catalog_selected_plugin_omission_bounds_runtime_capabilities",
        context_snapshot::format_request_history_snapshot(
            "A catalog omission suffix is reserved within the final selected-plugin bound after substituting a long Unicode runtime capability name.",
            &mock.requests(),
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}
