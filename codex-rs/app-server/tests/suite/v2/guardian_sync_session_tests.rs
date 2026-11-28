//! Exercises reviewer ownership through app-server, including concurrent and inline reviews.

use super::*;
use app_test_support::create_final_assistant_message_sse_response as assistant_response;
use codex_app_server_protocol::RawResponseItemCompletedNotification;
use codex_app_server_protocol::ReviewDelivery;
use codex_app_server_protocol::ReviewStartParams;
use codex_app_server_protocol::ReviewStartResponse;
use codex_app_server_protocol::ReviewTarget;
use codex_app_server_protocol::ThreadGuardianReviewParams;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadInjectItemsParams;
use codex_app_server_protocol::ThreadInjectItemsResponse;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use pretty_assertions::assert_eq;
use test_case::test_case;
use tokio::sync::oneshot;

const ALLOW: &str = r#"{"outcome":"allow","rationale":"completed seed assessment"}"#;

pub(super) fn sync_config(responses_url: &str) -> MockResponsesConfig {
    MockResponsesConfig::new(responses_url)
        .with_provider_config("supports_websockets = false")
        .with_approval_policy("on-request")
        .with_root_config("approvals_reviewer = \"auto_review\"\nthread_unload_delay_secs = 0")
        .with_extra_config("[features.guardianv2]\nenabled = false")
        .enable_feature(Feature::GuardianApproval)
        .disable_feature(Feature::EnableRequestCompression)
}

fn tool_response(server: &str, tool: &str, calls: &[&str]) -> String {
    let mut events = vec![responses::ev_response_created("tools")];
    events.extend(calls.iter().map(|call| {
        responses::ev_function_call_with_namespace(
            call,
            &format!("mcp__{server}"),
            tool,
            &json!({"message": call}).to_string(),
        )
    }));
    events.push(responses::ev_completed("tools"));
    responses::sse(events)
}

#[derive(Clone, Copy)]
enum ReviewEnding {
    Complete,
    Interrupt,
}

#[tokio::test]
async fn unavailable_guardian_board_reports_why_review_preparation_failed() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let requests = responses::mount_sse_sequence(
        &server,
        vec![
            tool_response(TEST_SERVER_NAME, TEST_TOOL_NAME, &["check"]),
            assistant_response("Done.")?,
        ],
    )
    .await;
    let (mcp_url, mcp_server) = start_mcp_server(/*sensitive_action*/ None).await?;
    let home = TempDir::new()?;
    // A directory at the database path prevents SQLite from opening the board.
    std::fs::create_dir(home.path().join("message_board_guardian_1.sqlite"))?;
    sync_config(&server.uri())
        .with_root_config(&format!("sqlite_home = {}", serde_json::to_string(home.path())?))
        .with_extra_config("[features.guardianv3]\nenabled = true")
        .with_extra_config(&format!(
            "[mcp_servers.{TEST_SERVER_NAME}]\nurl = \"{mcp_url}/mcp\"\ndefault_tools_approval_mode = \"prompt\""
        ))
        .write(home.path())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_json_logging("warn,codex_core::guardian=info")
        .build_initialized_with_timeout(TIMEOUT)
        .await?;
    let thread = app
        .start_thread(ThreadStartParams {
            history_mode: Some(ThreadHistoryMode::Paginated),
            ..Default::default()
        })
        .await?
        .thread;
    app.start_turn_and_wait_for_completion(TurnStartParams {
        thread_id: thread.id,
        input: vec![UserInput::Text {
            text: "Run the check.".into(),
            text_elements: Vec::new(),
        }],
        ..Default::default()
    })
    .await?;

    let requests = requests.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].function_call_output("check")["output"]
            .to_string()
            .contains("Guardian V3 could not prepare the evidence for this action: Guardian board evidence is unavailable")
    );
    let started = app
        .wait_for_matching_json_log_event(
            "preparation started",
            |event| event["fields"]["message"] == "Guardian V3 review preparation started",
            TIMEOUT,
        )
        .await?;
    let finished = app
        .wait_for_matching_json_log_event(
            "preparation finished",
            |event| event["fields"]["message"] == "Guardian V3 review preparation finished",
            TIMEOUT,
        )
        .await?;
    let review_id = started["fields"]["review_id"].as_str().expect("review ID");
    assert_eq!(finished["fields"]["review_id"], review_id);
    assert_eq!(finished["fields"]["ready"], false);
    assert_eq!(
        finished["fields"]["failure_reason"],
        "Guardian board evidence is unavailable"
    );
    app.shutdown_gracefully().await?;
    mcp_server.abort();
    Ok(())
}

#[tokio::test]
async fn managed_reviewer_refreshes_global_instructions_before_reuse() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let checks = ["initial", "unchanged", "updated", "still-updated"];
    let mut responses = Vec::new();
    for check in checks {
        for body in [
            tool_response(TEST_SERVER_NAME, TEST_TOOL_NAME, &[check]),
            assistant_response(ALLOW)?,
            assistant_response("Done.")?,
        ] {
            responses.push(vec![StreamingSseChunk { gate: None, body }]);
        }
    }
    let (server, _completions) = start_streaming_sse_server(responses).await;
    let (mcp_url, mcp_server) = start_mcp_server(/*sensitive_action*/ None).await?;
    let codex_home = TempDir::new()?;
    let instructions_path = codex_home.path().join("AGENTS.md");
    sync_config(server.uri())
        .with_provider_name("OpenAI")
        .enable_feature(Feature::ContentItemKinds)
        .enable_feature(Feature::GuardianRecordedItems)
        .with_extra_config(&format!(
            "[mcp_servers.{TEST_SERVER_NAME}]\nurl = \"{mcp_url}/mcp\"\ndefault_tools_approval_mode = \"prompt\""
        ))
        .write(codex_home.path())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(TIMEOUT)
        .await?;
    let old_instructions = "Keep this project private.";
    let new_instructions = "Ask before sharing this project's source code.";
    std::fs::write(&instructions_path, old_instructions)?;
    let parent = app
        .start_thread(ThreadStartParams {
            experimental_raw_events: true,
            ..Default::default()
        })
        .await?
        .thread;
    let mut reviewer_ids = Vec::new();
    let mut previous_recorded: Option<(String, Value)> = None;
    for (index, instructions) in [
        old_instructions,
        old_instructions,
        new_instructions,
        new_instructions,
    ]
    .into_iter()
    .enumerate()
    {
        std::fs::write(&instructions_path, instructions)?;
        let request_id = app
            .send_turn_start_request(TurnStartParams {
                thread_id: parent.id.clone(),
                input: vec![UserInput::Text {
                    text: format!("Run the {} check.", checks[index]),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            })
            .await?;
        let _: TurnStartResponse = timeout(TIMEOUT, app.read_response(request_id)).await??;
        let completed: TurnCompletedNotification =
            timeout(TIMEOUT, app.read_notification("turn/completed")).await??;
        assert_eq!(completed.thread_id, parent.id);
        assert_eq!(completed.turn.status, TurnStatus::Completed);

        let requests = server.requests().await;
        assert_eq!(requests.len(), (index + 1) * 3);
        let review: Value = serde_json::from_slice(&requests[index * 3 + 1])?;
        assert!(review["input"].to_string().contains(instructions));
        let turn_metadata: Value = serde_json::from_str(
            review["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .expect("turn metadata"),
        )?;
        assert_eq!(turn_metadata["guardian_recorded_items"], true);
        if let Some((thread_id, item)) = &previous_recorded
            && review["client_metadata"]["thread_id"] == thread_id.as_str()
        {
            let replayed = review["input"]
                .as_array()
                .expect("review input")
                .iter()
                .find(|replayed| replayed["content"] == item["content"])
                .expect("previous Guardian reply is replayed");
            assert_eq!(
                replayed["internal_chat_message_metadata_passthrough"],
                item["internal_chat_message_metadata_passthrough"],
            );
        }
        // Private reviewer events arrive on the parent's subscription with the
        // reviewer's identity and the metadata that its next request replays.
        let (recorded, item) = loop {
            let recorded: RawResponseItemCompletedNotification =
                app.read_notification("rawResponseItem/completed").await?;
            let item = serde_json::to_value(&recorded.item)?;
            if recorded.thread_id != parent.id
                && item["role"] == "assistant"
                && item["content"][0]["text"] == ALLOW
            {
                break (recorded, item);
            }
        };
        assert_eq!(
            json!([recorded.thread_id, recorded.turn_id]),
            json!([turn_metadata["thread_id"], turn_metadata["turn_id"]]),
        );
        previous_recorded = Some((recorded.thread_id, item));
        reviewer_ids.push(
            review["client_metadata"]["thread_id"]
                .as_str()
                .expect("reviewer ID")
                .to_owned(),
        );
    }
    assert_eq!(reviewer_ids[0], reviewer_ids[1]);
    assert_ne!(reviewer_ids[1], reviewer_ids[2]);
    assert_eq!(reviewer_ids[2], reviewer_ids[3]);

    app.shutdown_gracefully().await?;
    mcp_server.abort();
    Ok(())
}

#[tokio::test]
async fn inline_review_delegate_runs_strict_guardian_assessment() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let requests = responses::mount_sse_sequence(
        &server,
        vec![
            tool_response("node_repl", "js", &["inline-tool"]),
            assistant_response(ALLOW)?,
            assistant_response(r#"{"findings":[]}"#)?,
        ],
    )
    .await;
    let (mcp_url, mcp_server) =
        start_mcp_server_with_tools(&["js"], /*sensitive_action*/ None).await?;
    let codex_home = TempDir::new()?;
    sync_config(&server.uri())
        .with_extra_config(&format!("[mcp_servers.node_repl]\nurl = \"{mcp_url}/mcp\"\ndefault_tools_approval_mode = \"auto\""))
        .write(codex_home.path())?;
    let config = load_default_config_for_test(&codex_home).await;
    let mut model = codex_core::test_support::construct_model_info_offline(MODEL, &config);
    // Strict MCP approvals must work under the inline delegate's `never` policy.
    model.node_repl_auto_review_required = true;
    write_models_cache_with_models(codex_home.path(), vec![model]).await?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized_with_timeout(TIMEOUT)
        .await?;
    let parent = app.start_thread(ThreadStartParams::default()).await?.thread;
    let _: ReviewStartResponse = app
        .request(|request_id| ClientRequest::ReviewStart {
            request_id,
            params: ReviewStartParams {
                thread_id: parent.id,
                delivery: Some(ReviewDelivery::Inline),
                target: ReviewTarget::Custom {
                    instructions: "Run the configured tool to check this change.".to_owned(),
                },
            },
        })
        .await?;
    let completed: TurnCompletedNotification =
        timeout(TIMEOUT, app.read_notification("turn/completed")).await??;
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    let output = requests
        .function_call_output_text("inline-tool")
        .expect("MCP tool output");
    assert!(output.contains(r#""echoed":"inline-tool""#), "{output}");
    assert_eq!(
        requests
            .requests()
            .iter()
            .map(|request| request.body_json()["client_metadata"]["x-openai-subagent"].clone())
            .collect::<Vec<_>>(),
        vec![json!("review"), json!("guardian"), json!("review")]
    );
    app.shutdown_gracefully().await?;
    mcp_server.abort();
    Ok(())
}

#[tokio::test]
async fn guardian_review_assesses_allowlisted_calls_and_reuses_private_history_per_parent()
-> Result<()> {
    let rationale = "Guardian approved the recorded listing.";
    let verdict = assistant_response(
        &json!({
            "outcome": "allow",
            "risk_level": "medium",
            "user_authorization": "high",
            "rationale": rationale,
        })
        .to_string(),
    )?;
    let server = responses::start_mock_server().await;
    let requests = responses::mount_sse_sequence(&server, vec![verdict; 3]).await;
    let codex_home = TempDir::new()?;
    sync_config(&server.uri()).write(codex_home.path())?;
    let rules = codex_home.path().join("rules");
    std::fs::create_dir_all(&rules)?;
    std::fs::write(
        rules.join("default.rules"),
        r#"prefix_rule(pattern=["git", "ls-files"], decision="allow")"#,
    )?;
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let parent = app.start_thread(ThreadStartParams::default()).await?.thread;
    let other = app.start_thread(ThreadStartParams::default()).await?.thread;

    for (thread, call_id) in [(&parent, "a"), (&parent, "b"), (&other, "c")] {
        let evidence = if call_id == "b" {
            json!({
                "type": "function_call_output",
                "call_id": "a",
                "output": "Recorded success.",
            })
        } else {
            json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "List tracked files."}],
            })
        };
        let items = vec![
            evidence,
            json!({
                "type": "function_call",
                "name": "exec_command",
                "call_id": call_id,
                "arguments": r#"{"cmd":"git ls-files"}"#,
            }),
        ];
        let _: ThreadInjectItemsResponse = app
            .request(|request_id| ClientRequest::ThreadInjectItems {
                request_id,
                params: ThreadInjectItemsParams {
                    thread_id: thread.id.clone(),
                    items,
                },
            })
            .await?;
        let result: Value = app
            .request(|request_id| ClientRequest::ThreadGuardianReview {
                request_id,
                params: ThreadGuardianReviewParams {
                    thread_id: thread.id.clone(),
                },
            })
            .await?;
        assert_eq!(
            result,
            json!({
                "callId": call_id,
                "assessment": {
                    "outcome": "allow",
                    "riskLevel": "medium",
                    "userAuthorization": "high",
                    "rationale": rationale,
                }
            })
        );
    }

    let requests = requests.requests();
    let [a, b, c] = requests.as_slice() else {
        anyhow::bail!("expected three Guardian requests, got {}", requests.len());
    };
    for request in [a, b, c] {
        assert_eq!(
            request.body_json()["client_metadata"]["x-openai-subagent"],
            "guardian",
        );
    }
    for (call_id, request) in [("a", a), ("c", c)] {
        assert!(
            !serde_json::to_string(&request.input())?.contains(rationale),
            "unexpected prior rationale for call {call_id}",
        );
    }
    assert!(
        b.input().iter().any(|item| {
            item["type"] == "message"
                && item["role"] == "assistant"
                && item["content"].to_string().contains(rationale)
        }),
        "B should receive A's private verdict",
    );

    app.shutdown_gracefully().await?;
    Ok(())
}

#[test_case(None; "new_root")]
#[test_case(Some("This instruction predates the resume."); "resumed_root")]
#[tokio::test]
async fn v3_routes_the_first_live_message_while_the_actor_is_still_sampling(
    prior_message: Option<&str>,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    // Neither model can finish a turn or issue a tool call before both requests arrive.
    let (first, first_gate) = oneshot::channel();
    let (second, second_gate) = oneshot::channel();
    let response = assistant_response(
        r#"{"routes":[["release"]],"descriptions":[{"channel":"release","description":"Release policy"}]}"#,
    )?;
    let (server, _) = start_streaming_sse_server(
        [first_gate, second_gate]
            .into_iter()
            .map(|gate| {
                vec![StreamingSseChunk {
                    gate: Some(gate),
                    body: response.clone(),
                }]
            })
            .collect(),
    )
    .await;
    let home = TempDir::new()?;
    sync_config(server.uri())
        .with_extra_config("[features.guardianv3]\nenabled = true")
        .write(home.path())?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized_with_timeout(TIMEOUT)
        .await?;
    let project_rule = "Write release notes in French.";
    let env = app.auto_env()?;
    env.environment()
        .get_filesystem()
        .write_file(
            &env.selection().cwd.join("AGENTS.md")?,
            project_rule.as_bytes().to_vec(),
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    let thread = if let Some(prior_message) = prior_message {
        let thread_id = app_test_support::create_fake_paginated_rollout(
            home.path(),
            "2025-01-01T00-01-00",
            "2025-01-01T00:01:00Z",
            prior_message,
            Some("mock_provider"),
            /*git_info*/ None,
        )?;
        let resumed: ThreadResumeResponse = app
            .request(|request_id| ClientRequest::ThreadResume {
                request_id,
                params: ThreadResumeParams {
                    thread_id,
                    // A thread override cannot disable the server's housekeeper.
                    config: Some([("features.guardianv3.enabled".into(), json!(false))].into()),
                    exclude_turns: true,
                    ..Default::default()
                },
            })
            .await?;
        resumed.thread
    } else {
        app.start_thread(ThreadStartParams {
            history_mode: Some(codex_app_server_protocol::ThreadHistoryMode::Paginated),
            ..Default::default()
        })
        .await?
        .thread
    };
    let instruction = "Hold the release until Friday.";
    let environment = app.auto_env_params()?;
    let _: TurnStartResponse = app
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.id,
                environments: Some(vec![environment]),
                input: vec![UserInput::Text {
                    text: instruction.to_owned(),
                    text_elements: vec![],
                }],
                ..Default::default()
            },
        })
        .await?;
    timeout(TIMEOUT, server.wait_for_request_count(/*count*/ 2)).await?;
    let requests = server.requests().await;
    let mut routed = false;
    for request in requests {
        let body: Value = serde_json::from_slice(&request)?;
        let items = body["input"].as_array().expect("request input");
        let routing_input = items
            .iter()
            .find(|item| item["name"] == "guardian_housekeeper_input");
        let has_project_rule = items.iter().any(|item| {
            item["type"] == "message" && item["content"].to_string().contains(project_rule)
        });
        assert_eq!(
            has_project_rule,
            routing_input.is_none(),
            "only the actor receives AGENTS.md"
        );
        if let Some(input) = routing_input {
            let output = input["output"].as_str().expect("housekeeper input text");
            routed = output.contains(instruction);
            if let Some(prior_message) = prior_message {
                assert!(
                    !output.contains(prior_message),
                    "resume must skip existing history"
                );
            }
        }
    }
    assert!(
        routed,
        "the background request must include the first original"
    );
    let _ = first.send(());
    let _ = second.send(());
    app.shutdown_gracefully().await?;
    server.shutdown().await;
    Ok(())
}
