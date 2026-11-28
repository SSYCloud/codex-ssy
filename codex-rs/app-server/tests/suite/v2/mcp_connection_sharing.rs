//! Exercises protocol-gated stdio sharing through chat startup, tool dispatch, and shutdown.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use app_test_support::TestAppServer;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ExperimentalFeatureEnablementSetParams;
use codex_app_server_protocol::ExperimentalFeatureEnablementSetResponse;
use codex_app_server_protocol::McpServerToolCallParams;
use codex_app_server_protocol::McpServerToolCallResponse;
use codex_app_server_protocol::ThreadClosedNotification;
use codex_app_server_protocol::ThreadUnsubscribeParams;
use codex_app_server_protocol::ThreadUnsubscribeResponse;
use codex_app_server_protocol::ThreadUnsubscribeStatus;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::time::timeout;

async fn set_sharing(app: &mut TestAppServer, enabled: bool) -> Result<()> {
    let enablement = BTreeMap::from([("mcp_connection_sharing".to_string(), enabled)]);
    let response: ExperimentalFeatureEnablementSetResponse = app
        .request(
            |request_id| ClientRequest::ExperimentalFeatureEnablementSet {
                request_id,
                params: ExperimentalFeatureEnablementSetParams {
                    enablement: enablement.clone(),
                },
            },
        )
        .await?;
    assert_eq!(response.enablement, enablement);
    Ok(())
}

async fn call_servers(
    app: &mut TestAppServer,
    thread_id: &str,
) -> Result<HashMap<&'static str, String>> {
    let mut processes = HashMap::new();
    for name in ["alpha", "beta"] {
        let response: McpServerToolCallResponse = app
            .request(|request_id| ClientRequest::McpServerToolCall {
                request_id,
                params: McpServerToolCallParams {
                    environment_id: None,
                    thread_id: thread_id.to_string(),
                    server: name.to_string(),
                    tool: "echo".to_string(),
                    arguments: Some(json!({ "message": "ping" })),
                    meta: Some(json!({"codex/connectionLease": "forged"})),
                },
            })
            .await?;
        let result = response.structured_content.expect("echo result");
        let process = result["echo"]
            .as_str()
            .expect("the fixture identifies its process");
        processes.insert(name, process.to_owned());
    }
    Ok(processes)
}

async fn unload_thread(app: &mut TestAppServer, thread_id: &str) -> Result<()> {
    let response: ThreadUnsubscribeResponse = app
        .request(|request_id| ClientRequest::ThreadUnsubscribe {
            request_id,
            params: ThreadUnsubscribeParams {
                thread_id: thread_id.to_string(),
            },
        })
        .await?;
    assert_eq!(
        response,
        ThreadUnsubscribeResponse {
            status: ThreadUnsubscribeStatus::Unsubscribed,
        }
    );
    let closed: ThreadClosedNotification = timeout(
        Duration::from_secs(/*secs*/ 10),
        app.read_notification("thread/closed"),
    )
    .await??;
    assert_eq!(
        closed,
        ThreadClosedNotification {
            thread_id: thread_id.to_string(),
        }
    );
    Ok(())
}
