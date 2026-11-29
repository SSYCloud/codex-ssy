use codex_api::AuthProvider;
use codex_api::ModelsClient;
use codex_api::Provider;
use codex_api::RetryConfig;
use codex_client::ReqwestTransport;
use codex_http_client::HttpClientBuilder;
use http::HeaderMap;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[derive(Clone, Default)]
struct DummyAuth;

impl AuthProvider for DummyAuth {
    fn add_auth_headers(&self, _headers: &mut HeaderMap) -> Result<(), codex_api::AuthError> {
        Ok(())
    }
}

fn provider(base_url: &str) -> Provider {
    Provider {
        name: "test".to_string(),
        base_url: base_url.to_string(),
        query_params: None,
        headers: HeaderMap::new(),
        retry: RetryConfig {
            max_attempts: 1,
            base_delay: std::time::Duration::from_millis(1),
            retry_429: false,
            retry_5xx: true,
            retry_transport: true,
        },
        stream_idle_timeout: std::time::Duration::from_secs(1),
    }
}

#[tokio::test]
async fn invalid_models_response_reports_bounded_decode_metadata() {
    let server = MockServer::start().await;
    for (body, category, column_offset) in [
        (
            json!({ "object": "list", "data": [{ "id": "private-model" }] }).to_string(),
            "Data",
            0,
        ),
        (
            json!({ "models": "private-value".repeat(4096) }).to_string(),
            "Data",
            1,
        ),
        (r#"{"models":]}"#.to_string(), "Syntax", 1),
        (r#"{"models":["#.to_string(), "Eof", 0),
    ] {
        let response = Mock::given(method("GET"))
            .and(path("/models"))
            .respond_with(ResponseTemplate::new(200).set_body_string(&body))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let transport = ReqwestTransport::from_http_client(
            HttpClientBuilder::new()
                .build_direct()
                .expect("test HTTP client should build"),
        );
        let provider = provider(&server.uri());
        let request_url = ModelsClient::<ReqwestTransport>::request_url(&provider, "0.1.0");
        let client = ModelsClient::new(transport, provider, Arc::new(DummyAuth));

        let error = client
            .list_models(
                request_url,
                HeaderMap::new(),
                /*response_body_limit_bytes*/ None,
            )
            .await
            .expect_err("invalid catalog should fail to decode");

        assert_eq!(
            error.to_string(),
            format!(
                "stream error: failed to decode models response: {category} at line 1 column {} (body: {} bytes)",
                body.len() - column_offset,
                body.len()
            )
        );
        drop(response);
    }
}
