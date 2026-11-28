//! Exercises workspace switching through the app-server's public account API.

use super::*;
use codex_app_server_protocol::AccountSessionsResponse;
use pretty_assertions::assert_eq;

#[derive(Clone, Copy, PartialEq)]
enum SwitchScenario {
    Success,
    MissingWorkspace,
    DuplicateWorkspace,
    InvalidRouting,
    Unauthorized,
    PendingLogin,
    RequiresSignIn,
    BrowserSignIn,
    GovernmentWorkspace,
}

#[tokio::test]
async fn account_session_list_is_empty_without_a_managed_chatgpt_login() -> Result<()> {
    let home = TempDir::new()?;
    let mut app = TestAppServer::builder()
        .with_codex_home(home.path())
        .with_env_overrides(&[("OPENAI_API_KEY", None)])
        .build_initialized()
        .await?;
    for api_key in [None, Some("test-api-key")] {
        if let Some(api_key) = api_key {
            let id = app
                .send_request(
                    "account/login/start",
                    Some(json!({
                        "type": "apiKey", "apiKey": api_key,
                    })),
                )
                .await?;
            let _: LoginAccountResponse = app.read_response(id).await?;
        }
        let id = app
            .send_request(
                "accountSession/list",
                Some(json!({
                    "refreshWorkspaceMetadata": true,
                })),
            )
            .await?;
        let response: AccountSessionsResponse = app.read_response(id).await?;
        assert_eq!(
            response,
            AccountSessionsResponse {
                active_session_id: None,
                sessions: vec![]
            }
        );
    }
    Ok(())
}
