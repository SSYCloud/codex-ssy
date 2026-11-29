//! Verifies provider selection and requirements at app-server input and queue admission boundaries.

use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ThreadQueueAddParams;
use codex_app_server_protocol::ThreadQueueAddResponse;
use codex_app_server_protocol::ThreadQueueListParams;
use codex_app_server_protocol::ThreadQueueListResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::UserInput;
use core_test_support::responses;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use tokio::sync::oneshot;
use tokio::time::timeout;
use wiremock::MockServer;

#[test_case("other"; "selection_changes")]
#[test_case("gateway"; "definition_changes")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_requirement_changes_reject_inputs_to_existing_threads(
    required_selection: &str,
) -> Result<()> {
    let (release_response, response_gate) = oneshot::channel();
    let (gateway, _) = start_streaming_sse_server(vec![vec![
        StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![responses::ev_response_created("response-1")]),
        },
        StreamingSseChunk {
            gate: Some(response_gate),
            body: responses::sse(vec![responses::ev_completed("response-1")]),
        },
    ]])
    .await;
    // Use a dedicated server because this test asserts that no traffic reaches it.
    let other = MockServer::builder().start().await;
    let home = TempDir::new()?;
    MockResponsesConfig::new(gateway.uri())
        .enable_feature(codex_features::Feature::Goals)
        .write(home.path())?;
    let requirements = format!(
        r#"
model_provider = "gateway"
[model_providers.gateway]
name = "Gateway"
base_url = "{}/v1"
[model_providers.other]
name = "Other"
base_url = "{}/v1"
"#,
        gateway.uri(),
        other.uri(),
    );
    let requirements_path = home.path().join("requirements.toml");
    std::fs::write(&requirements_path, &requirements)?;
    let mut server = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_json_logging("warn")
        .build_initialized()
        .await?;
    let started = server.start_thread(ThreadStartParams::default()).await?;
    let input = vec![UserInput::Text {
        text: "Continue.".to_string(),
        text_elements: Vec::new(),
    }];
    let id = server
        .send_turn_start_request(TurnStartParams {
            thread_id: started.thread.id.clone(),
            input: input.clone(),
            ..Default::default()
        })
        .await?;
    let wait = Duration::from_secs(/*secs*/ 60);
    let active: TurnStartResponse = timeout(wait, server.read_response(id)).await??;
    timeout(wait, gateway.wait_for_request_count(/*count*/ 1)).await?;
    let queued: ThreadQueueAddResponse = server
        .request(|request_id| ClientRequest::ThreadQueueAdd {
            request_id,
            params: ThreadQueueAddParams {
                responsesapi_client_metadata: None,
                thread_id: started.thread.id.clone(),
                input: input.clone(),
                client_user_message_id: "queued-message".into(),
            },
        })
        .await?;

    let id = server
        .send_raw_request(
            "thread/goal/set",
            Some(json!({
                "threadId": started.thread.id, "objective": "Original goal"
            })),
        )
        .await?;
    let _: codex_app_server_protocol::ThreadGoalSetResponse = server.read_response(id).await?;

    let updated = if required_selection == "other" {
        requirements.replace("model_provider = \"gateway\"", "model_provider = \"other\"")
    } else {
        requirements.replace(gateway.uri(), &other.uri())
    };
    std::fs::write(requirements_path, updated)?;
    let provider_error =
        codex_app_server_protocol::ModelProviderError::ModelProviderPolicyConflict {
            model_provider: "gateway".into(),
            required_model_provider: required_selection.into(),
        };
    let expected_error = JSONRPCErrorError {
        code: -32600,
        message: provider_error.to_string(),
        data: Some(serde_json::to_value(provider_error)?),
    };
    for (method, params) in [
        ("thread/resume", json!({"threadId": started.thread.id})),
        (
            "thread/guardianReview",
            json!({"threadId": started.thread.id, "toolCall": {
                "type": "function_call", "name": "exec_command", "call_id": "blocked",
                "arguments": r#"{"cmd":"pwd"}"#,
            }}),
        ),
        (
            "thread/goal/set",
            json!({"threadId": started.thread.id, "objective": "Blocked objective"}),
        ),
        (
            "turn/start",
            json!({ "threadId": started.thread.id, "input": input }),
        ),
        (
            "turn/steer",
            json!({ "threadId": started.thread.id, "input": input, "expectedTurnId": active.turn.id }),
        ),
        (
            "review/start",
            json!({ "threadId": started.thread.id, "target": { "type": "custom", "instructions": "Review this change." }, "delivery": "inline" }),
        ),
    ] {
        let id = server.send_raw_request(method, Some(params)).await?;
        let error = server
            .read_stream_until_error_message(RequestId::Integer(id))
            .await?;
        assert_eq!(error.error, expected_error);
    }

    let id = server
        .send_raw_request(
            "thread/goal/get",
            Some(json!({"threadId": started.thread.id})),
        )
        .await?;
    let goal: codex_app_server_protocol::ThreadGoalGetResponse = server.read_response(id).await?;
    assert_eq!(goal.goal.expect("existing goal").objective, "Original goal");
    let id = server
        .send_raw_request(
            "thread/goal/set",
            Some(json!({"threadId": started.thread.id, "status": "paused"})),
        )
        .await?;
    let _: codex_app_server_protocol::ThreadGoalSetResponse = server.read_response(id).await?;
    let id = server
        .send_raw_request(
            "thread/goal/clear",
            Some(json!({"threadId": started.thread.id})),
        )
        .await?;
    let _: codex_app_server_protocol::ThreadGoalClearResponse = server.read_response(id).await?;
    let id = server
        .send_raw_request(
            "thread/queue/start",
            Some(json!({
                "threadId": started.thread.id,
                "queuedSubmissionId": queued.queued_submission.id,
            })),
        )
        .await?;
    let error = server
        .read_stream_until_error_message(RequestId::Integer(id))
        .await?;
    assert_eq!(error.error, expected_error);
    let queue: ThreadQueueListResponse = server
        .request(|request_id| ClientRequest::ThreadQueueList {
            request_id,
            params: ThreadQueueListParams {
                thread_id: started.thread.id.clone(),
                cursor: None,
                limit: None,
            },
        })
        .await?;
    assert_eq!(
        queue,
        ThreadQueueListResponse {
            data: vec![queued.queued_submission.clone()],
            next_cursor: None,
        }
    );
    let id = server
        .send_raw_request(
            "thread/queue/delete",
            Some(json!({
                "threadId": started.thread.id, "queuedSubmissionId": queued.queued_submission.id
            })),
        )
        .await?;
    let _: codex_app_server_protocol::ThreadQueueDeleteResponse = server.read_response(id).await?;
    release_response.send(()).expect("release active response");
    timeout(
        wait,
        server.read_stream_until_notification_message("turn/completed"),
    )
    .await??;
    for (method, params) in [
        (
            "thread/compact/start",
            json!({"threadId": started.thread.id}),
        ),
        (
            "thread/goal/set",
            json!({"threadId": started.thread.id, "objective": "Blocked new goal"}),
        ),
    ] {
        let id = server.send_raw_request(method, Some(params)).await?;
        let error = server
            .read_stream_until_error_message(RequestId::Integer(id))
            .await?;
        assert_eq!(error.error, expected_error);
    }
    assert_eq!(gateway.requests().await.len(), 1);
    let other_requests = other.received_requests().await.expect("recorded requests");
    assert!(
        other_requests.is_empty(),
        "unexpected requests to replacement provider: {:?}",
        other_requests
            .iter()
            .map(|request| (request.method.as_str(), request.url.path()))
            .collect::<Vec<_>>()
    );
    gateway.shutdown().await;
    Ok(())
}
