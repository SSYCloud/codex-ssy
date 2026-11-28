#![cfg(test)]

use std::path::Path;
use std::time::Duration;

use codex_aws_auth::AwsAccessKeys;
use codex_login::AuthCredentialsStoreMode;
use codex_login::AuthKeyringBackendKind;
use http::HeaderValue;
use http::Method;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

use super::*;

fn write_chatgpt_auth(codex_home: &Path, token: &str, account: &str) {
    write_chatgpt_auth_with_claims(
        codex_home,
        token,
        Some(account),
        serde_json::json!({"chatgpt_user_id": "user", "chatgpt_plan_type": "pro"}),
    );
}

fn write_chatgpt_auth_with_claims(
    codex_home: &Path,
    token: &str,
    account: Option<&str>,
    claims: serde_json::Value,
) {
    let id_token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &serde_json::json!({"https://api.openai.com/auth": claims}),
        &jsonwebtoken::EncodingKey::from_secret(b"executor-auth-test"),
    )
    .unwrap();
    std::fs::write(
        codex_home.join("auth.json"),
        serde_json::to_vec(&serde_json::json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": id_token,
                "access_token": token,
                "refresh_token": "test-refresh-token",
                "account_id": account,
            },
            "last_refresh": chrono::Utc::now(),
        }))
        .unwrap(),
    )
    .unwrap();
}

async fn stored_chatgpt_provider(codex_home: &Path) -> SharedAuthProvider {
    let auth_manager = Arc::new(
        AuthManager::new(
            codex_home.to_path_buf(),
            /*enable_codex_api_key_env*/ false,
            AuthCredentialsStoreMode::File,
            /*forced_chatgpt_workspace_id*/ None,
            /*chatgpt_base_url*/ None,
            AuthKeyringBackendKind::default(),
            codex_login::test_support::transport_default_auth_route_config(),
        )
        .await,
    );
    let initial_auth = auth_manager.auth_cached().expect("load initial auth");
    chatgpt_auth_provider(auth_manager, &initial_auth).unwrap()
}

#[tokio::test]
async fn chatgpt_executor_follows_disk_rotation_without_restart() {
    let home = TempDir::new().unwrap();
    write_chatgpt_auth(home.path(), "initial-token", "account");
    let provider = stored_chatgpt_provider(home.path()).await;
    for token in ["initial-token", "rotated-token", "rotated-again"] {
        write_chatgpt_auth(home.path(), token, "account");
        let headers = provider.apply_auth_headers(HeaderMap::new()).await.unwrap();
        let mut expected = HeaderMap::new();
        expected.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        expected.insert("ChatGPT-Account-ID", HeaderValue::from_static("account"));
        assert_eq!(headers, expected);
    }
}

#[tokio::test]
async fn chatgpt_executor_rejects_account_switch_and_recovers_original_identity() {
    let home = TempDir::new().unwrap();
    write_chatgpt_auth(home.path(), "initial-token", "account");
    let provider = stored_chatgpt_provider(home.path()).await;

    let rejected = provider.to_auth_headers().unwrap();
    write_chatgpt_auth(home.path(), "other-token", "other-account");
    assert!(!provider.refresh_after_unauthorized(rejected.clone()).await);
    assert!(provider.apply_auth_headers(HeaderMap::new()).await.is_err());
    assert!(provider.to_auth_headers().is_err());

    write_chatgpt_auth(home.path(), "restored-token", "account");
    assert!(provider.refresh_after_unauthorized(rejected).await);
    assert_eq!(
        provider.apply_auth_headers(HeaderMap::new()).await.unwrap()[http::header::AUTHORIZATION],
        "Bearer restored-token"
    );
}

#[tokio::test]
async fn chatgpt_executor_does_not_reuse_credentials_after_logout() {
    let home = TempDir::new().unwrap();
    write_chatgpt_auth(home.path(), "initial-token", "account");
    let provider = stored_chatgpt_provider(home.path()).await;
    std::fs::remove_file(home.path().join("auth.json")).unwrap();
    assert!(provider.apply_auth_headers(HeaderMap::new()).await.is_err());
    assert!(provider.to_auth_headers().is_err());
}

#[tokio::test]
async fn executor_rejects_incomplete_or_empty_bearer() {
    for missing_refresh in [true, false] {
        let home = TempDir::new().unwrap();
        write_chatgpt_auth(home.path(), "initial", "account");
        let provider = stored_chatgpt_provider(home.path()).await;
        let path = home.path().join("auth.json");
        let mut doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        if missing_refresh {
            doc.as_object_mut().unwrap().remove("last_refresh");
        } else {
            doc["tokens"]["access_token"] = serde_json::json!("");
        }
        std::fs::write(path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(matches!(
            provider.apply_auth_headers(HeaderMap::new()).await,
            Err(AuthError::Build(_))
        ));
    }
}

#[tokio::test]
async fn chatgpt_executor_rejects_rotation_with_incomplete_identity() {
    for (account, user) in [
        (Some("account"), None),
        (None, Some("user")),
        (Some("account"), Some("")),
        (Some(" "), Some("user")),
    ] {
        let home = TempDir::new().unwrap();
        let claims = serde_json::json!({"chatgpt_user_id": user});
        write_chatgpt_auth_with_claims(home.path(), "initial", account, claims.clone());
        let provider = stored_chatgpt_provider(home.path()).await;
        assert!(provider.apply_auth_headers(HeaderMap::new()).await.is_ok());
        assert!(
            !provider
                .refresh_after_unauthorized(provider.to_auth_headers().unwrap())
                .await
        );
        write_chatgpt_auth_with_claims(home.path(), "replacement", account, claims);
        assert!(provider.apply_auth_headers(HeaderMap::new()).await.is_err());
        assert!(provider.to_auth_headers().is_err());
    }
}

#[tokio::test]
async fn chatgpt_executor_rejects_changed_user_and_workspace_policy() {
    for claims in [
        serde_json::json!({"chatgpt_user_id": "other-user", "chatgpt_plan_type": "pro"}),
        serde_json::json!({"chatgpt_user_id": "user", "chatgpt_plan_type": "enterprise"}),
        serde_json::json!({"chatgpt_user_id": "user", "chatgpt_plan_type": "pro", "chatgpt_account_is_fedramp": true}),
    ] {
        let home = TempDir::new().unwrap();
        write_chatgpt_auth(home.path(), "initial", "account");
        let provider = stored_chatgpt_provider(home.path()).await;
        write_chatgpt_auth_with_claims(home.path(), "replacement", Some("account"), claims);
        assert!(provider.apply_auth_headers(HeaderMap::new()).await.is_err());
        assert!(provider.to_auth_headers().is_err());
    }
}

#[tokio::test]
async fn chatgpt_executor_rejects_same_owner_agent_identity() {
    let home = TempDir::new().unwrap();
    write_chatgpt_auth_with_claims(
        home.path(),
        "initial",
        Some("test-account-id"),
        serde_json::json!({"chatgpt_user_id": "test-user-id", "chatgpt_plan_type": "pro"}),
    );
    let provider = stored_chatgpt_provider(home.path()).await;
    let agent_manager = codex_login::test_support::auth_manager_with_agent_identity()
        .await
        .unwrap();
    let Some(CodexAuth::AgentIdentity(agent)) = agent_manager.auth_cached() else {
        panic!("expected agent identity fixture");
    };
    std::fs::write(
        home.path().join("auth.json"),
        serde_json::to_vec(&serde_json::json!({
            "auth_mode": codex_protocol::auth::AuthMode::AgentIdentity,
            "agent_identity": agent.record(),
        }))
        .unwrap(),
    )
    .unwrap();
    // Ensure the fixture is a valid, loadable credential for the same owner.
    assert!(matches!(
        CodexAuth::from_auth_storage(
            home.path(),
            AuthCredentialsStoreMode::File,
            /*chatgpt_base_url*/ None,
            AuthKeyringBackendKind::default(),
            &codex_login::test_support::transport_default_auth_route_config(),
        )
        .await
        .unwrap(),
        Some(CodexAuth::AgentIdentity(_))
    ));
    assert!(provider.apply_auth_headers(HeaderMap::new()).await.is_err());
    assert!(provider.to_auth_headers().is_err());
}

async fn test_provider() -> AwsSigV4AuthProvider {
    let context = AwsAuthContext::load_with_access_keys(
        AwsAuthConfig {
            profile: None,
            region: Some("us-east-1".to_string()),
            service: "execute-api".to_string(),
        },
        AwsAccessKeys {
            access_key_id: "test-access-key".to_string(),
            secret_access_key: "test-secret-key".to_string(),
            session_token: Some("test-session-token".to_string()),
        },
        codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    )
    .await
    .expect("load fixture signing context");
    AwsSigV4AuthProvider { context }
}

#[tokio::test]
async fn signs_requests_without_changing_payload_or_metadata() {
    let provider = test_provider().await;
    let url = "https://executor.example.com/connect?environment_id=environment-1";
    for mut request in [
        Request::new(Method::GET, url.to_string()),
        Request::new(Method::POST, url.to_string())
            .with_json(&serde_json::json!({"transport": "direct_jsonrpc_v1"})),
        Request::new(Method::POST, url.to_string())
            .with_json(&serde_json::json!({"transport": "direct_jsonrpc_v1"}))
            .with_compression(RequestCompression::Zstd),
    ] {
        request
            .headers
            .insert("session_id", HeaderValue::from_static("session-1"));
        request
            .headers
            .insert("x-custom-header", HeaderValue::from_static("preserved"));
        request.timeout = Some(Duration::from_secs(3));
        let method = request.method.clone();
        let expected = request
            .prepare_body_for_send()
            .expect("prepare fixture body");
        let signed = provider
            .apply_auth(request)
            .await
            .expect("sign fixture request");

        assert_eq!(signed.method, method);
        assert_eq!(signed.url, url);
        assert_eq!(signed.timeout, Some(Duration::from_secs(3)));
        assert_eq!(signed.body, expected.body.clone().map(RequestBody::Raw));
        assert_eq!(signed.compression, RequestCompression::None);
        for (name, value) in &expected.headers {
            assert_eq!(signed.headers.get(name), Some(value));
        }
        assert_eq!(signed.headers["x-amz-security-token"], "test-session-token");
        assert!(signed.headers.contains_key("x-amz-date"));
        let authorization = signed.headers[http::header::AUTHORIZATION]
            .to_str()
            .unwrap();
        assert!(authorization.starts_with("AWS4-HMAC-SHA256 "));
        assert!(authorization.contains("/us-east-1/execute-api/aws4_request"));
        assert_eq!(signed.prepare_body_for_send().unwrap().body, expected.body);
    }
}

#[tokio::test]
async fn invalid_signing_request_is_a_permanent_auth_error() {
    let provider = test_provider().await;
    let error = provider
        .apply_auth(Request::new(Method::GET, "not a URL".to_string()))
        .await
        .expect_err("invalid URL should fail signing");
    assert!(matches!(error, AuthError::Build(_)));
}

#[tokio::test]
async fn invalid_signing_configuration_is_rejected() {
    let config = AwsAuthConfig {
        profile: None,
        region: Some("us-east-1".to_string()),
        service: " ".to_string(),
    };
    let error = aws_sigv4_auth_provider(
        config,
        codex_http_client::HttpClientFactory::new(
            codex_http_client::OutboundProxyPolicy::ReqwestDefault,
        ),
    )
    .await
    .err()
    .expect("empty service should fail configuration");
    assert!(matches!(error, AwsAuthError::EmptyService));
}
