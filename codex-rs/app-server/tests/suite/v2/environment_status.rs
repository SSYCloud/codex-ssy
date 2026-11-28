use std::time::Duration;

use anyhow::Result;
use app_test_support::TestAppServer;
use app_test_support::to_response;
use codex_app_server_protocol::EnvironmentAddParams;
use codex_app_server_protocol::EnvironmentAddResponse;
use codex_app_server_protocol::EnvironmentStatusKind;
use codex_app_server_protocol::EnvironmentStatusParams;
use codex_app_server_protocol::EnvironmentStatusResponse;
use codex_app_server_protocol::JSONRPCResponse;
use codex_app_server_protocol::RequestId;
use tokio::time::sleep;
use tokio::time::timeout;


const RPC_TIMEOUT: Duration = Duration::from_secs(10);

async fn add_environment(
    app_server: &mut TestAppServer,
    environment_id: &str,
    exec_server_url: &str,
) -> Result<()> {
    let params = EnvironmentAddParams {
        skills: None,
        auth_bearer_token: None,
        websocket_request_id: None,
        environment_id: environment_id.to_string(),
        exec_server_url: exec_server_url.to_string(),
        connect_timeout_ms: None,
    };
    let add_request_id = app_server
        .send_raw_request("environment/add", Some(serde_json::to_value(params)?))
        .await?;
    let add_response: JSONRPCResponse = timeout(
        RPC_TIMEOUT,
        app_server.read_stream_until_response_message(RequestId::Integer(add_request_id)),
    )
    .await??;
    let _: EnvironmentAddResponse = to_response(add_response)?;
    Ok(())
}

async fn read_environment_status(
    app_server: &mut TestAppServer,
    environment_id: &str,
) -> Result<EnvironmentStatusResponse> {
    let params = EnvironmentStatusParams {
        environment_id: environment_id.to_string(),
    };
    let request_id = app_server
        .send_raw_request("environment/status", Some(serde_json::to_value(params)?))
        .await?;
    let response: JSONRPCResponse = timeout(
        RPC_TIMEOUT,
        app_server.read_stream_until_response_message(RequestId::Integer(request_id)),
    )
    .await??;
    to_response(response)
}

async fn wait_for_status(
    app_server: &mut TestAppServer,
    environment_id: &str,
    expected: EnvironmentStatusKind,
) -> Result<EnvironmentStatusResponse> {
    timeout(RPC_TIMEOUT, async {
        loop {
            let response = read_environment_status(app_server, environment_id).await?;
            if response.status == expected {
                return Ok(response);
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}
