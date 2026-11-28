//! Requirements reads report the authentication policy enforced by the running server.

use anyhow::Result;
use app_test_support::TestAppServer;
use codex_app_server_protocol::Account;
use codex_app_server_protocol::GetAccountParams;
use codex_app_server_protocol::GetAccountResponse;
use codex_app_server_protocol::RequestId;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::timeout;
use wiremock::MockServer;

const READ_TIMEOUT: Duration = Duration::from_secs(/*secs*/ 60);

async fn start_server(
    config: &str,
    requirements: Option<&str>,
) -> Result<(TempDir, TestAppServer)> {
    let home = TempDir::new()?;
    std::fs::write(home.path().join("config.toml"), config)?;
    if let Some(requirements) = requirements {
        std::fs::write(home.path().join("requirements.toml"), requirements)?;
    }
    let server = TestAppServer::builder()
        .with_codex_home(home.path())
        .build_initialized_with_timeout(READ_TIMEOUT)
        .await?;
    Ok((home, server))
}

async fn read_requirements(server: &mut TestAppServer) -> Result<Value> {
    let id = server.send_config_requirements_read_request().await?;
    timeout(READ_TIMEOUT, server.read_response(id)).await?
}

#[test_case(""; "removed")]
#[test_case("allowed_login_methods = ['chatgpt']"; "changed")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_uses_running_auth_policy(refreshed: &str) -> Result<()> {
    let (home, mut server) = start_server("", Some("allowed_login_methods = ['api']")).await?;
    std::fs::write(home.path().join("requirements.toml"), refreshed)?;
    assert_eq!(
        read_requirements(&mut server).await?["requirements"]["allowedLoginMethods"],
        json!(["api"])
    );
    let id = server.send_login_account_chatgpt_request().await?;
    let error = timeout(
        READ_TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert!(error.error.message.contains("disabled"), "{error:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_rejects_invalid_login_method() -> Result<()> {
    let (home, mut server) = start_server("", /*requirements*/ None).await?;
    std::fs::write(
        home.path().join("requirements.toml"),
        "allowed_login_methods = ['saml']",
    )?;
    let id = server.send_config_requirements_read_request().await?;
    let error = timeout(
        READ_TIMEOUT,
        server.read_stream_until_error_message(RequestId::Integer(id)),
    )
    .await??;
    assert!(
        error.error.message.contains("allowed_login_methods"),
        "{error:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_requirements_read_preserves_api_only_bedrock_without_chatgpt_requests() -> Result<()>
{
    let backend = MockServer::start().await;
    let (_home, mut server) = start_server(
        &format!(
            r#"
forced_login_method = "api"
chatgpt_base_url = "{}/backend-api"
model_provider = "amazon-bedrock"
[model_providers.amazon-bedrock]
base_url = "https://bedrock.example.com/v1"
[model_providers.amazon-bedrock.auth]
command = "print-token"
"#,
            backend.uri()
        ),
        /*requirements*/ None,
    )
    .await?;
    assert_eq!(
        read_requirements(&mut server).await?["requirements"]["allowedLoginMethods"],
        json!(["api"])
    );
    let id = server
        .send_get_account_request(GetAccountParams {
            refresh_token: false,
        })
        .await?;
    let account: GetAccountResponse = timeout(READ_TIMEOUT, server.read_response(id)).await??;
    assert_eq!(
        account,
        GetAccountResponse {
            user_id: None,
            account: Some(Account::AmazonBedrock {
                uses_codex_managed_credentials: false
            }),
            requires_openai_auth: false,
            workspace_routing: None,
        }
    );
    assert!(
        backend
            .received_requests()
            .await
            .expect("recorded requests")
            .is_empty()
    );
    Ok(())
}
