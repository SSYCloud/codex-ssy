//! Account API regressions for enterprise policy, persisted authority, and login attempts.

use super::*;
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context;
use codex_app_server::in_process::InProcessClientHandle;
use codex_app_server::in_process::InProcessServerEvent;
use codex_config::test_support::CloudConfigBundleFixture;
use keyring::credential::Credential;
use keyring::credential::CredentialApi;
use keyring::credential::CredentialBuilderApi;
use keyring::credential::CredentialPersistence;
use keyring::mock::MockCredential;
use pretty_assertions::assert_eq;
use serde_json::Value;
use test_case::test_case;
use tokio::io::AsyncReadExt;
use wiremock::matchers::body_partial_json;
use wiremock::matchers::header;

const WORKSPACE_ID_REFRESHED: &str = "123e4567-e89b-42d3-a456-426614174012";

#[test_case(false; "current_policy")]
#[test_case(true; "policy_load_failure")]
#[tokio::test]
async fn logout_reloads_persisted_workspace_and_its_enterprise_policy(
    policy_load_failure: bool,
) -> Result<()> {
    let server = MockServer::start().await;
    for (workspace, issuer) in [
        (WORKSPACE_ID_INITIAL, "https://initial-idp.example"),
        (WORKSPACE_ID_REFRESHED, "https://next-idp.example"),
    ] {
        let contents = if policy_load_failure && workspace == WORKSPACE_ID_REFRESHED {
            "invalid = [".to_string()
        } else {
            format!(
                r#"[mcp_enterprise_managed_auth.idp]
issuer = "{issuer}"
client_id = "enterprise-client""#
            )
        };
        Mock::given(method("GET"))
            .and(path("/backend-api/wham/config/bundle"))
            .and(header("chatgpt-account-id", workspace))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    CloudConfigBundleFixture::enterprise_config(contents).into_bundle(),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/oauth/revoke"))
        .and(body_partial_json(json!({
            "token": "next-refresh-token",
            "token_type_hint": "refresh_token",
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let codex_home = TempDir::new()?;
    create_config_toml(
        codex_home.path(),
        CreateConfigTomlParams {
            chatgpt_base_url: Some(format!("{}/backend-api", server.uri())),
            ..Default::default()
        },
    )?;
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("initial-token")
            .refresh_token("initial-refresh-token")
            .account_id(WORKSPACE_ID_INITIAL)
            .chatgpt_user_id("enterprise-user")
            .plan_type("business"),
        AuthCredentialsStoreMode::File,
    )?;
    // Keep the real platform keyring out of this API test. Enterprise cleanup
    // failure must still permit revocation and removal of the selected account.
    if !policy_load_failure {
        std::fs::write(codex_home.path().join("mcp-oauth-locks"), "not a directory")?;
    }
    let refresh_url = format!("{}/oauth/token", server.uri());
    let mut app = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .with_env_overrides(&[
            ("OPENAI_API_KEY", None),
            (REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR, Some(&refresh_url)),
        ])
        .build_initialized_with_timeout(DEFAULT_READ_TIMEOUT)
        .await?;

    // Simulate a second process switching workspaces while this server caches A.
    write_chatgpt_auth(
        codex_home.path(),
        ChatGptAuthFixture::new("next-token")
            .refresh_token("next-refresh-token")
            .account_id(WORKSPACE_ID_REFRESHED)
            .chatgpt_user_id("enterprise-user")
            .plan_type("business"),
        AuthCredentialsStoreMode::File,
    )?;
    let id = app.send_logout_account_request().await?;
    let response: LogoutAccountResponse =
        timeout(DEFAULT_READ_TIMEOUT, app.read_response(id)).await??;
    assert_eq!(response, LogoutAccountResponse {});
    let notification = timeout(
        DEFAULT_READ_TIMEOUT,
        app.read_stream_until_notification_message("account/updated"),
    )
    .await??;
    let notification: ServerNotification = notification.try_into()?;
    let ServerNotification::AccountUpdated(account) = notification else {
        bail!("unexpected notification: {notification:?}");
    };
    assert_eq!(
        account,
        AccountUpdatedNotification {
            reason: None,
            auth_mode: None,
            plan_type: None,
        }
    );
    assert!(!codex_home.path().join("auth.json").exists());
    if policy_load_failure {
        assert!(
            !codex_home.path().join("mcp-oauth-locks").exists(),
            "invalid current policy must not select any enterprise credential for deletion"
        );
    }
    Ok(())
}

fn enterprise_callback(start: &Value, issuer: &str, callback_port: u16) -> Result<Url> {
    let query = Url::parse(
        start["authorizationUrl"]
            .as_str()
            .context("authorization URL")?,
    )?
    .query_pairs()
    .into_owned()
    .collect::<HashMap<_, _>>();
    let mut callback = Url::parse(query.get("redirect_uri").context("redirect_uri")?)?;
    assert_eq!(
        (callback.scheme(), callback.host_str(), callback.port()),
        ("http", Some("127.0.0.1"), Some(callback_port))
    );
    callback
        .query_pairs_mut()
        .append_pair("code", "enterprise-code")
        .append_pair("state", query.get("state").context("state")?)
        .append_pair("iss", issuer);
    Ok(callback)
}

async fn enterprise_rpc(
    client: &InProcessClientHandle,
    method: &str,
    params: Value,
) -> Result<Value> {
    let request = serde_json::from_value(
        json!({"id":uuid::Uuid::new_v4().to_string(),"method":method,"params":params}),
    )?;
    let response = timeout(DEFAULT_READ_TIMEOUT, client.request(request))
        .await
        .with_context(|| format!("timed out waiting for {method}"))??;
    response.map_err(|error| anyhow::anyhow!("{method}: {}", error.message))
}

async fn enterprise_completion(client: &mut InProcessClientHandle) -> Result<Value> {
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            match client
                .next_event()
                .await
                .context("app-server notification")?
            {
                InProcessServerEvent::ServerNotification(notification) => {
                    if let ServerNotification::McpServerOauthLoginCompleted(notification) =
                        *notification
                    {
                        return Ok(serde_json::to_value(notification)?);
                    }
                }
                event => bail!("unexpected app-server event: {event:?}"),
            }
        }
    })
    .await
    .context("timed out waiting for enterprise login completion")?
}

type AccountReadGate = Arc<
    Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
>;

#[derive(Default)]
struct TestKeyring {
    credentials: Mutex<HashMap<(String, String), Arc<MockCredential>>>,
    account_read: AccountReadGate,
}

struct TestCredential(Arc<MockCredential>, Option<AccountReadGate>);

impl CredentialApi for TestCredential {
    fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
        self.0.set_secret(secret)
    }
    fn get_secret(&self) -> keyring::Result<Vec<u8>> {
        let pending = self
            .1
            .as_ref()
            .and_then(|gate| gate.lock().expect("account read gate").take());
        if let Some((arrived, release)) = pending {
            let _ = arrived.send(());
            let _ = release.recv();
        }
        self.0.get_secret()
    }
    fn delete_credential(&self) -> keyring::Result<()> {
        self.0.delete_credential()
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl CredentialBuilderApi for TestKeyring {
    fn build(
        &self,
        _target: Option<&str>,
        service: &str,
        user: &str,
    ) -> keyring::Result<Box<Credential>> {
        let credential = self
            .credentials
            .lock()
            .expect("mock keyring")
            .entry((service.into(), user.into()))
            .or_default()
            .clone();
        Ok(Box::new(TestCredential(
            credential,
            (service == "Codex Auth").then(|| Arc::clone(&self.account_read)),
        )))
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn persistence(&self) -> CredentialPersistence {
        CredentialPersistence::ProcessOnly
    }
}
