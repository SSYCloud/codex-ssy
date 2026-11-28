//! Test captured ChatGPT credentials and runtime proofs on helper requests.

use super::*;
use base64::Engine;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::path;

fn actor_token() -> String {
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json!({
        "iss": "https://auth.openai.com/", "session_id": "login-a",
        "https://api.openai.com/auth": {"user_id": "user-a", "chatgpt_account_id": "workspace-a"},
    }).to_string());
    format!("header.{claims}.signature")
}

#[tokio::test]
async fn standalone_apply_keeps_custom_backend_auth_when_runtime_feature_is_enabled() {
    let server = MockServer::start().await;
    let token = actor_token();
    Mock::given(path("/task"))
        .and(wiremock::matchers::header(
            "authorization",
            format!("Bearer {token}"),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    let home = tempfile::TempDir::new().unwrap();
    codex_login::auth::login_with_chatgpt_auth_tokens(
        home.path(),
        &token,
        "workspace-a",
        /*chatgpt_plan_type*/ None,
    )
    .unwrap();
    let mut config = codex_core::config::ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .build()
        .await
        .unwrap();
    config.chatgpt_base_url = server.uri();
    config
        .features
        .enable(Feature::RuntimeAgentInstances)
        .unwrap();
    let response: serde_json::Value = chatgpt_get_request(&config, "task".into()).await.unwrap();
    assert_eq!(response, json!({"ok": true}));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].headers.contains_key("x-openai-agent-assertion"));
    server.verify().await;
}

#[tokio::test]
async fn standalone_apply_rejects_unsupported_openai_destination() {
    let home = tempfile::TempDir::new().unwrap();
    let mut config = codex_core::config::ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .build()
        .await
        .unwrap();
    config.chatgpt_base_url = "https://future.openai.com/backend-api".into();
    config
        .features
        .enable(Feature::RuntimeAgentInstances)
        .unwrap();

    let error = chatgpt_get_request::<serde_json::Value>(&config, "task".into())
        .await
        .unwrap_err();
    assert!(matches!(
        error
            .downcast_ref::<codex_protocol::error::CodexErr>()
            .map(codex_protocol::error::CodexErr::details),
        Some(codex_protocol::error::CodexErrorDetails::UnsupportedOperation(_))
    ));
}
