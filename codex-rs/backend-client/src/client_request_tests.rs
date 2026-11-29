use std::process::Command;
use std::sync::Arc;

use base64::Engine;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_http_client::cache_system_proxy_route_for_test;
use pretty_assertions::assert_eq;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_json;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

use super::*;

#[tokio::test]
async fn transcribe_audio_posts_multipart_file_and_returns_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/backend-api/transcribe"))
        .and(header("authorization", "Bearer test-token"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "Hello there."})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let client = Client::new(
        format!("{}/backend-api", server.uri()),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )
    .with_bearer_token("test-token".to_string())
    .unwrap();

    let audio = b"\0\xff\x80\r\n";
    let text = client.transcribe_audio("audio/mp4", audio).await.unwrap();
    assert_eq!(text, "Hello there.");

    let request = server.received_requests().await.unwrap().pop().unwrap();
    let boundary = request.headers[CONTENT_TYPE]
        .to_str()
        .unwrap()
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let expected_body = [
        format!("--{boundary}\r\n").as_bytes(),
        b"Content-Disposition: form-data; name=\"file\"; filename=\"audio.m4a\"\r\n",
        b"Content-Type: audio/mp4\r\n\r\n",
        audio,
        format!("\r\n--{boundary}--\r\n").as_bytes(),
    ]
    .concat();
    assert_eq!(request.body, expected_body);
}

#[tokio::test]
async fn statsig_bootstrap_uses_chatgpt_auth_and_unwraps_evaluations() -> Result<()> {
    let server = MockServer::start().await;
    let payload = r#"{"feature_gates":{}}"#;
    Mock::given(method("POST"))
        .and(path("/backend-api/wham/statsig/bootstrap"))
        .and(header("authorization", "Bearer test-token"))
        .and(header("chatgpt-account-id", "test-account"))
        .and(body_json(serde_json::json!({
            "target_app": "PUBLIC-EVERYTHING-LEAKS-codex-cli",
            "stable_id": "test-install",
            "app_version": "1.0",
            "locale": "en-US",
            "system_name": "test-os",
            "system_version": "1",
            "window_type": "cli",
            "brand_name": "codex"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "statsigPayload": payload
        })))
        .expect(1)
        .mount(&server)
        .await;
    let client = Client::new_without_redirects(
        format!("{}/backend-api", server.uri()),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )
    .with_bearer_token("test-token".into())?
    .with_chatgpt_account_id("test-account");
    let values = client
        .statsig_bootstrap(&crate::StatsigBootstrapContext {
            target_app: "PUBLIC-EVERYTHING-LEAKS-codex-cli",
            stable_id: "test-install".into(),
            app_version: "1.0".into(),
            locale: Some("en-US".into()),
            system_name: "test-os".into(),
            system_version: "1".into(),
            window_type: "cli",
            brand_name: "codex",
        })
        .await?;
    assert_eq!(values, payload);
    Ok(())
}

#[tokio::test]
async fn client_preserves_supplied_factory_and_typed_policy_denial() {
    let controller = codex_http_client::NetworkPolicyController::default();
    let client = Client::new(
        "https://example.test",
        HttpClientFactory::new(OutboundProxyPolicy::RespectSystemProxy)
            .with_network_policy(controller.policy()),
    );
    assert_eq!(
        client.http.outbound_proxy_policy(),
        OutboundProxyPolicy::RespectSystemProxy
    );
    let denied = client.get_config_bundle().await;
    assert!(matches!(denied, Err(RequestError::Policy(_))));
}

#[test]
fn list_tasks_url_omits_empty_query_and_encodes_all_parameters() {
    let client = Client::new(
        "https://example.test",
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    );

    assert_eq!(
        client
            .list_tasks_url(
                /*limit*/ None, /*task_filter*/ None, /*environment_id*/ None,
                /*cursor*/ None,
            )
            .unwrap(),
        "https://example.test/api/codex/tasks/list"
    );
    assert_eq!(
        client
            .list_tasks_url(
                /*limit*/ Some(10),
                /*task_filter*/ Some("mine / shared"),
                /*environment_id*/ Some("env&one"),
                /*cursor*/ Some("next=page"),
            )
            .unwrap(),
        "https://example.test/api/codex/tasks/list?limit=10&task_filter=mine+%2F+shared&cursor=next%3Dpage&environment_id=env%26one"
    );
}

const BLOCKED_ORIGIN: &str = "http://127.0.0.1:0";

fn run_without_environment_proxies(test_name: &str) -> bool {
    const CHILD: &str = "CODEX_BOOTSTRAP_PROXY_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let mut command = Command::new(std::env::current_exe().expect("test executable"));
    command.arg("--exact").arg(test_name).env(CHILD, "1");
    for key in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        command.env_remove(key);
    }
    let output = command.output().expect("run isolated proxy test");
    assert!(
        output.status.success(),
        "{test_name} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

fn fallback_client(base_url: &str) -> Client {
    Client::new(
        base_url,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault).with_system_proxy_fallback(),
    )
    .with_auth_provider(Arc::new(codex_model_provider::BearerAuthProvider::new(
        "bootstrap-token".to_string(),
    )))
    .unwrap()
    .with_chatgpt_account_id("workspace-123")
    .with_user_agent("bootstrap-test")
}

#[tokio::test]
async fn bootstrap_gets_resolve_each_fallback_destination_and_preserve_headers() {
    if run_without_environment_proxies(
        "client::request_tests::bootstrap_gets_resolve_each_fallback_destination_and_preserve_headers",
    ) {
        return;
    }
    for (base_suffix, api_prefix) in [("", "/api/codex"), ("/backend-api", "/wham")] {
        let bundle_proxy = MockServer::start().await;
        let accounts_proxy = MockServer::start().await;
        let base_url = format!("{BLOCKED_ORIGIN}{base_suffix}");
        let client = fallback_client(&base_url);
        for (endpoint, proxy) in [
            ("config/bundle", &bundle_proxy),
            ("accounts/check", &accounts_proxy),
        ] {
            let endpoint_path = format!("{base_suffix}{api_prefix}/{endpoint}");
            cache_system_proxy_route_for_test(
                &format!("{base_url}{api_prefix}/{endpoint}"),
                proxy.uri(),
            );
            Mock::given(method("GET"))
                .and(path(endpoint_path))
                .and(header("authorization", "Bearer bootstrap-token"))
                .and(header("chatgpt-account-id", "workspace-123"))
                .and(header("user-agent", "bootstrap-test"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
                .expect(1)
                .mount(proxy)
                .await;
        }
        client.get_config_bundle().await.expect("cloud bundle");
        client.get_accounts_check().await.expect("accounts check");
        bundle_proxy.verify().await;
        accounts_proxy.verify().await;
    }
}

#[tokio::test]
async fn bootstrap_gets_honor_disabled_fallback() {
    if run_without_environment_proxies(
        "client::request_tests::bootstrap_gets_honor_disabled_fallback",
    ) {
        return;
    }
    let proxy = MockServer::start().await;
    let base_url = BLOCKED_ORIGIN;
    for endpoint in ["config/bundle", "accounts/check"] {
        cache_system_proxy_route_for_test(&format!("{base_url}/api/codex/{endpoint}"), proxy.uri());
    }
    let client = Client::new(
        base_url,
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    );
    assert!(client.get_config_bundle().await.is_err());
    assert!(client.get_accounts_check().await.is_err());
    assert_eq!(proxy.received_requests().await.unwrap_or_default().len(), 0);
}

#[tokio::test]
async fn bootstrap_gets_preserve_network_policy_with_fallback_enabled() {
    let issuer = MockServer::start().await;
    let proxy = MockServer::start().await;
    for endpoint in ["config/bundle", "accounts/check"] {
        cache_system_proxy_route_for_test(
            &format!("{}/api/codex/{endpoint}", issuer.uri()),
            proxy.uri(),
        );
    }
    let controller = codex_http_client::NetworkPolicyController::default();
    let client = Client::new(
        issuer.uri(),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault)
            .with_system_proxy_fallback()
            .with_network_policy(controller.policy()),
    );
    assert!(matches!(
        client.get_config_bundle().await,
        Err(RequestError::Policy(_))
    ));
    assert!(matches!(
        client.get_accounts_check().await,
        Err(RequestError::Policy(_))
    ));
    assert_eq!(
        issuer.received_requests().await.unwrap_or_default().len(),
        0
    );
    assert_eq!(proxy.received_requests().await.unwrap_or_default().len(), 0);
}

#[tokio::test]
async fn identity_header_errors_preserve_credential_recovery() {
    for (code, recoverable) in [
        ("invalid_agent_instance_assertion", false),
        ("token_expired", true),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/codex/accounts/check"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header(
                        "x-error-json",
                        base64::engine::general_purpose::STANDARD
                            .encode(serde_json::json!({"error": {"code": code}}).to_string()),
                    )
                    .set_body_json(serde_json::json!({"detail": "Unauthorized"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = Client::new(
            server.uri(),
            HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
        );
        let error = client.get_accounts_check().await.unwrap_err();
        assert_eq!(error.status(), Some(StatusCode::UNAUTHORIZED));
        assert_eq!(error.is_unauthorized(), recoverable, "{code}");
        server.verify().await;
    }
}
