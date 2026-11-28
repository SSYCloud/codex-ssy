mod streamable_http_test_support;

use std::collections::HashMap;
use std::time::Duration;

use base64::Engine;
use codex_config::types::AuthKeyringBackendKind;
use codex_config::types::OAuthCredentialsStoreMode;
use codex_exec_server::Environment;
use codex_rmcp_client::McpAuthState;
use codex_rmcp_client::McpOAuthRefreshMode;
use codex_rmcp_client::OAuthDiscoveryTimeout;
use codex_rmcp_client::StreamableHttpRedirectMode;
use codex_rmcp_client::determine_streamable_http_auth_status;
use codex_utils_cargo_bin::cargo_bin;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use tokio::process::Command;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::body_string_contains;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;


const SERVER_NAME: &str = "test-streamable-http-oauth-startup";
const EXPIRED_ACCESS_TOKEN: &str = "expired-access-token";
const REFRESH_TOKEN: &str = "valid-refresh-token";
const REFRESHED_ACCESS_TOKEN: &str = "refreshed-access-token";
const RESOURCE_API_KEY: &str = "resource-api-key-secret";
const RESOURCE_USER_AGENT: &str = "resource-only-user-agent";
const MCP_USER_AGENT: &str = concat!("codex-mcp-client/", env!("CARGO_PKG_VERSION"));
const CHILD_SERVER_URL_ENV: &str = "MCP_TEST_OAUTH_STARTUP_SERVER_URL";
const CLIENT_SECRET: &str = "configured-client-secret";
const CHILD_CONFIDENTIAL_CLIENT_ID_ENV: &str = "MCP_TEST_OAUTH_CONFIDENTIAL_CLIENT_ID";
const CHILD_REFRESH_MODE_ENV: &str = "MCP_TEST_OAUTH_REFRESH_MODE";
const CHILD_HELPER_COMMAND_ENV: &str = "MCP_TEST_OAUTH_STARTUP_HELPER_COMMAND";
const CHILD_RESOURCE_API_KEY_ENV: &str = "MCP_TEST_OAUTH_STARTUP_RESOURCE_API_KEY";
const CHILD_STORED_ISSUER_ENV: &str = "MCP_TEST_OAUTH_STARTUP_STORED_ISSUER";
const CHILD_ACCESS_TOKEN_EXPIRY_ENV: &str = "MCP_TEST_OAUTH_STARTUP_ACCESS_TOKEN_EXPIRY";
const CHILD_REFRESH_SUCCEEDS_ENV: &str = "MCP_TEST_REFRESH_SUCCEEDS";
const LEGACY_REFRESHABLE_SERVER_URL: &str = "https://legacy-refreshable.example/mcp";
const UNEXPIRED_SERVER_URL: &str = "https://unexpired.example/mcp";
const REFRESHABLE_SERVER_URL: &str = "https://refreshable.example/mcp";

#[derive(Clone, Copy)]
enum OAuthStartupScenario {
    DirectAuthorizationMetadata,
    ClientSecretBasic,
    ClientSecretPost,
    OidcMetadataAfter503,
    GatewayHeadersHelper,
    SameOriginGatewayHeadersHelper,
    ProtectedResourceMetadata,
}

#[derive(Clone, Copy)]
enum IssuerMismatchAccessToken {
    Expired,
    Unexpired,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn rejects_confidential_client_id_mismatch_before_contacting_provider() -> anyhow::Result<()>
{
    let server = MockServer::start().await;
    let codex_home = TempDir::new()?;
    let status = Command::new(std::env::current_exe()?)
        .args(["oauth_startup_child", "--exact", "--ignored", "--nocapture"])
        .env("CODEX_HOME", codex_home.path())
        .env(CHILD_SERVER_URL_ENV, format!("{}/mcp", server.uri()))
        .env(CHILD_STORED_ISSUER_ENV, server.uri())
        .env(CHILD_RESOURCE_API_KEY_ENV, RESOURCE_API_KEY)
        .env(CHILD_CONFIDENTIAL_CLIENT_ID_ENV, "different-client-id")
        .status()
        .await?;
    assert!(status.success(), "OAuth startup child failed: {status}");
    assert!(
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty()
    );
    Ok(())
}

async fn assert_expired_token_refresh(
    scenario: OAuthStartupScenario,
    refresh_mode: McpOAuthRefreshMode,
) -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let authorization_server = MockServer::start().await;
    let same_origin_gateway = matches!(
        scenario,
        OAuthStartupScenario::SameOriginGatewayHeadersHelper
    );
    let token_server = if same_origin_gateway {
        &server
    } else {
        &authorization_server
    };
    let resource_url = format!("{}/mcp", server.uri());
    let (server_url, mcp_path, authorization_metadata_path) = match scenario {
        OAuthStartupScenario::DirectAuthorizationMetadata
        | OAuthStartupScenario::ClientSecretBasic
        | OAuthStartupScenario::ClientSecretPost
        | OAuthStartupScenario::GatewayHeadersHelper
        | OAuthStartupScenario::SameOriginGatewayHeadersHelper => (
            resource_url.clone(),
            "/mcp",
            "/.well-known/oauth-authorization-server/mcp",
        ),
        OAuthStartupScenario::ProtectedResourceMetadata => (
            format!("{resource_url}/?oauth=initialize"),
            "/mcp/",
            "/.well-known/oauth-authorization-server",
        ),
        OAuthStartupScenario::OidcMetadataAfter503 => (
            resource_url.clone(),
            "/mcp",
            "/mcp/.well-known/openid-configuration",
        ),
    };

    if matches!(scenario, OAuthStartupScenario::OidcMetadataAfter503) {
        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server/mcp"))
            .respond_with(ResponseTemplate::new(503))
            .expect(2)
            .mount(&server)
            .await;
    }

    if matches!(scenario, OAuthStartupScenario::ProtectedResourceMetadata) {
        let resource_metadata_url = format!("{}/resource-metadata", server.uri());
        Mock::given(method("GET"))
            .and(path(mcp_path))
            .respond_with(ResponseTemplate::new(401).insert_header(
                "www-authenticate",
                format!("Bearer resource_metadata=\"{resource_metadata_url}\""),
            ))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/resource-metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "resource": resource_url,
                "authorization_servers": [server.uri()],
            })))
            .expect(2)
            .mount(&server)
            .await;
    }

    let mut authorization_metadata = json!({
        "issuer": server_url.clone(),
        "authorization_endpoint": format!("{}/oauth/authorize", token_server.uri()),
        "token_endpoint": format!("{}/oauth/token", token_server.uri()),
        "scopes_supported": [""],
    });
    if matches!(scenario, OAuthStartupScenario::ProtectedResourceMetadata) {
        authorization_metadata["issuer"] = json!(server.uri());
    }
    let client_auth_method = match scenario {
        OAuthStartupScenario::ClientSecretBasic => Some("client_secret_basic"),
        OAuthStartupScenario::ClientSecretPost => Some("client_secret_post"),
        OAuthStartupScenario::DirectAuthorizationMetadata
        | OAuthStartupScenario::OidcMetadataAfter503
        | OAuthStartupScenario::GatewayHeadersHelper
        | OAuthStartupScenario::SameOriginGatewayHeadersHelper
        | OAuthStartupScenario::ProtectedResourceMetadata => None,
    };
    if let Some(method) = client_auth_method {
        authorization_metadata["token_endpoint_auth_methods_supported"] = json!([method]);
    }
    let authorization_server_issuer = authorization_metadata["issuer"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("authorization metadata should include issuer"))?
        .to_string();

    let helper_directory = TempDir::new()?;
    let helper_invocations = helper_directory.path().join("helper-invocations");
    Mock::given(method("GET"))
        .and(path(authorization_metadata_path))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(authorization_metadata))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .and(header(
            "user-agent",
            if same_origin_gateway {
                RESOURCE_USER_AGENT
            } else {
                MCP_USER_AGENT
            },
        ))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains(format!(
            "refresh_token={REFRESH_TOKEN}"
        )))
        .and({
            let expected_resource = resource_url.clone();
            move |request: &Request| {
                url::form_urlencoded::parse(&request.body)
                    .any(|(name, value)| name == "resource" && value == expected_resource)
            }
        })
        .and(move |request: &Request| match client_auth_method {
            Some("client_secret_basic") => {
                let encoded = base64::engine::general_purpose::STANDARD
                    .encode(format!("test-client-id:{CLIENT_SECRET}"));
                request
                    .headers
                    .get("authorization")
                    .is_some_and(|value| value.as_bytes() == format!("Basic {encoded}").as_bytes())
                    && !request
                        .body
                        .windows(CLIENT_SECRET.len())
                        .any(|value| value == CLIENT_SECRET.as_bytes())
            }
            Some("client_secret_post") => {
                let form: HashMap<_, _> = url::form_urlencoded::parse(&request.body).collect();
                form.get("client_id")
                    .is_some_and(|value| value == "test-client-id")
                    && form
                        .get("client_secret")
                        .is_some_and(|value| value == CLIENT_SECRET)
                    && !request.headers.contains_key("authorization")
            }
            _ => true,
        })
        .respond_with(move |request: &Request| {
            if same_origin_gateway
                && request
                    .headers
                    .get("x-helper-generation")
                    .is_some_and(|generation| generation == "1")
            {
                ResponseTemplate::new(/*s*/ 401)
            } else {
                let response = ResponseTemplate::new(/*s*/ 200).set_body_json(json!({
                    "access_token": REFRESHED_ACCESS_TOKEN,
                    "token_type": "Bearer",
                    "expires_in": 7200,
                    "refresh_token": REFRESH_TOKEN,
                }));
                if refresh_mode == McpOAuthRefreshMode::Coordinated {
                    // Longer than the child's handshake timeout: refresh must finish first.
                    response.set_delay(Duration::from_secs(/*secs*/ 2))
                } else {
                    response
                }
            }
        })
        .expect(if same_origin_gateway { 2 } else { 1 })
        .mount(token_server)
        .await;
    Mock::given(method("POST"))
        .and(path(mcp_path))
        .and(header("user-agent", RESOURCE_USER_AGENT))
        .and(header("x-api-key", RESOURCE_API_KEY))
        .and(header(
            "authorization",
            format!("Bearer {REFRESHED_ACCESS_TOKEN}"),
        ))
        .respond_with(|request: &Request| {
            let body: Value = match request.body_json() {
                Ok(body) => body,
                Err(_) => {
                    return ResponseTemplate::new(400).set_body_string("invalid JSON-RPC request");
                }
            };
            match body.get("method").and_then(Value::as_str) {
                Some("initialize") => ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": body.get("id").cloned().unwrap_or(Value::Null),
                    "result": {
                        "protocolVersion": body
                            .pointer("/params/protocolVersion")
                            .cloned()
                            .unwrap_or_else(|| json!("2025-06-18")),
                        "capabilities": {},
                        "serverInfo": {
                            "name": "oauth-startup-test",
                            "version": "0.0.0-test",
                        },
                    },
                })),
                Some("notifications/initialized") => ResponseTemplate::new(202),
                method => ResponseTemplate::new(400)
                    .set_body_string(format!("unexpected JSON-RPC method: {method:?}")),
            }
        })
        .expect(2)
        .mount(&server)
        .await;

    let codex_home = TempDir::new()?;
    let with_headers_helper = matches!(
        scenario,
        OAuthStartupScenario::GatewayHeadersHelper
            | OAuthStartupScenario::SameOriginGatewayHeadersHelper
    );

    // Credential storage resolves CODEX_HOME from the process environment.
    // Run the client half of the test in an ignored helper test so it can use
    // an isolated home without mutating the parent test runner's environment.
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["oauth_startup_child", "--exact", "--ignored", "--nocapture"])
        .env("CODEX_HOME", codex_home.path())
        .env(CHILD_SERVER_URL_ENV, server_url)
        .env(CHILD_STORED_ISSUER_ENV, authorization_server_issuer)
        .env(CHILD_RESOURCE_API_KEY_ENV, RESOURCE_API_KEY)
        .env(
            CHILD_REFRESH_MODE_ENV,
            if refresh_mode == McpOAuthRefreshMode::Coordinated {
                "coordinated"
            } else {
                "legacy"
            },
        )
        .env("MCP_TEST_AMBIENT_SECRET", "must-not-reach-helper");
    if client_auth_method.is_some() {
        command.env(CHILD_CONFIDENTIAL_CLIENT_ID_ENV, "test-client-id");
    }
    if with_headers_helper {
        command.env(
            CHILD_HELPER_COMMAND_ENV,
            format!(
                "\"{}\" --http-headers-helper \"{}\"",
                cargo_bin("test_streamable_http_server")?.display(),
                helper_invocations.display(),
            ),
        );
    }
    let status = command.status().await?;
    assert!(status.success(), "OAuth startup child failed: {status}");
    let persisted_credentials =
        std::fs::read_to_string(codex_home.path().join(".credentials.json"))?;
    assert!(!persisted_credentials.contains(CLIENT_SECRET));
    assert!(!persisted_credentials.contains("client_secret"));
    if with_headers_helper {
        assert_eq!(
            std::fs::read_to_string(helper_invocations)?,
            if same_origin_gateway { "xx" } else { "x" }
        );
        let requests = server.received_requests().await.unwrap_or_default();
        assert!(requests.iter().all(|request| {
            request
                .headers
                .get("proxy-authorization")
                .is_some_and(|value| value == "Bearer gateway-token")
        }));
    }
    let authorization_requests = authorization_server
        .received_requests()
        .await
        .ok_or_else(|| anyhow::anyhow!("authorization server should record requests"))?;
    server.verify().await;
    authorization_server.verify().await;
    if same_origin_gateway {
        assert!(authorization_requests.is_empty());
        return Ok(());
    }
    assert_eq!(authorization_requests.len(), 1);
    assert_eq!(authorization_requests[0].headers.get("x-api-key"), None);
    assert_eq!(
        authorization_requests[0].headers.get("proxy-authorization"),
        None
    );
    assert_eq!(
        authorization_requests[0]
            .headers
            .get("user-agent")
            .map(http::HeaderValue::as_bytes),
        Some(MCP_USER_AGENT.as_bytes())
    );

    Ok(())
}

async fn assert_issuer_mismatch_startup(
    access_token: IssuerMismatchAccessToken,
) -> anyhow::Result<()> {
    let issuer_a = MockServer::start().await;
    let issuer_b = MockServer::start().await;
    let mcp_server = MockServer::start().await;
    let server_url = format!("{}/mcp", mcp_server.uri());
    let resource_metadata_url = format!("{}/resource-metadata", mcp_server.uri());

    Mock::given(method("GET"))
        .and(path("/mcp"))
        .respond_with(ResponseTemplate::new(401).insert_header(
            "www-authenticate",
            format!("Bearer resource_metadata=\"{resource_metadata_url}\""),
        ))
        .expect(1)
        .mount(&mcp_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/resource-metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": server_url,
            "authorization_servers": [issuer_b.uri()],
        })))
        .expect(1)
        .mount(&mcp_server)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": issuer_b.uri(),
            "authorization_endpoint": format!("{}/oauth/authorize", issuer_b.uri()),
            "token_endpoint": format!("{}/oauth/token", issuer_b.uri()),
            "scopes_supported": [""],
        })))
        .expect(1)
        .mount(&issuer_b)
        .await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header(
            "authorization",
            format!("Bearer {EXPIRED_ACCESS_TOKEN}"),
        ))
        .respond_with(ResponseTemplate::new(401).insert_header(
            "www-authenticate",
            format!("Bearer resource_metadata=\"{resource_metadata_url}\""),
        ))
        .expect(match access_token {
            IssuerMismatchAccessToken::Expired => 0,
            IssuerMismatchAccessToken::Unexpired => 1,
        })
        .mount(&mcp_server)
        .await;

    let stored_issuer = issuer_a.uri();
    let status = run_issuer_startup_child(
        &server_url,
        &stored_issuer,
        match access_token {
            IssuerMismatchAccessToken::Expired => "expired",
            IssuerMismatchAccessToken::Unexpired => "unexpired",
        },
    )
    .await?;

    assert!(
        status.success(),
        "issuer mismatch startup child failed: {status}"
    );
    let issuer_b_requests = issuer_b.received_requests().await.unwrap_or_default();
    assert!(
        issuer_b_requests
            .iter()
            .all(|request| request.url.path() != "/oauth/token"),
        "stored refresh token must not be posted to the replacement issuer"
    );
    mcp_server.verify().await;
    issuer_b.verify().await;
    Ok(())
}

async fn run_issuer_startup_child(
    server_url: &str,
    stored_issuer: &str,
    access_token_expiry: &str,
) -> anyhow::Result<std::process::ExitStatus> {
    let codex_home = TempDir::new()?;
    Ok(Command::new(std::env::current_exe()?)
        .args([
            "issuer_startup_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env("CODEX_HOME", codex_home.path())
        .env(CHILD_SERVER_URL_ENV, server_url)
        .env(CHILD_STORED_ISSUER_ENV, stored_issuer)
        .env(CHILD_ACCESS_TOKEN_EXPIRY_ENV, access_token_expiry)
        .status()
        .await?)
}

async fn auth_status(server_url: &str) -> anyhow::Result<McpAuthState> {
    determine_streamable_http_auth_status(
        SERVER_NAME,
        server_url,
        /*bearer_token_env_var*/ None,
        /*http_headers*/ None,
        /*env_http_headers*/ None,
        OAuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
        Environment::default_for_tests().get_http_client(),
        OAuthDiscoveryTimeout::LOCAL,
        StreamableHttpRedirectMode::Legacy,
    )
    .await
}
