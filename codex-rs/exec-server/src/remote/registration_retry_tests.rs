//! Confirmed conflicts and pre-write auth outages permit replay; ambiguous results remain terminal.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_api::AuthProvider;
use http::HeaderMap;
use pretty_assertions::assert_eq;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::EnvironmentRegistryClient;
use crate::NoiseChannelIdentity;

const ENVIRONMENT_ID: &str = "registration-retry-test";
const CONFLICT_BODY: &str =
    r#"{"error":{"code":"registration_conflict","message":"registration unavailable"}}"#;
const CONFLICT_WITH_STRING_DETAIL_BODY: &str = r#"{"error":{"code":"registration_conflict","message":"registration unavailable"},"detail":"additional diagnostics"}"#;
const CONFLICT_WITH_STRUCTURED_DETAIL_BODY: &str = r#"{"error":{"code":"registration_conflict","message":"registration unavailable"},"detail":{"code":"registration_denied","message":"additional diagnostics"}}"#;
const AUTH_UNAVAILABLE_BODY: &str = r#"{"detail":{"code":"authentication_service_unavailable","message":"Authentication service unavailable"}}"#;
const ERROR_BODY: &str =
    r#"{"error":{"code":"registration_denied","message":"registration unavailable"}}"#;
const ERROR_WITH_AUTH_DETAIL_BODY: &str = r#"{"error":{"code":"registration_denied","message":"registration unavailable"},"detail":{"code":"authentication_service_unavailable","message":"Authentication service unavailable"}}"#;
const SUCCESS_BODY: &str = r#"{"environment_id":"registration-retry-test","url":"ws://localhost/relay","security_profile":"noise_hybrid_ik_v1","executor_registration_id":"committed-registration"}"#;

#[derive(Debug, Default)]
struct RegistrationAuthProvider {
    calls: AtomicUsize,
    fail_first: bool,
    stall_first: bool,
}

impl AuthProvider for RegistrationAuthProvider {
    fn add_auth_headers(&self, _headers: &mut HeaderMap) -> Result<(), codex_api::AuthError> {
        Ok(())
    }

    fn apply_auth_headers(&self, headers: HeaderMap) -> codex_api::AuthHeadersFuture<'_> {
        if self.calls.fetch_add(1, Ordering::Relaxed) == 0 && self.fail_first {
            return Box::pin(async {
                if self.stall_first {
                    std::future::pending::<()>().await;
                }
                Err(codex_api::AuthError::Transient(
                    "metadata unavailable".to_string(),
                ))
            });
        }
        Box::pin(async move { Ok(headers) })
    }
}

#[tokio::test]
async fn transient_credential_failure_retries_before_sending_registration() -> anyhow::Result<()> {
    for stall_first in [false, true] {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_raw(SUCCESS_BODY, "application/json"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let provider = Arc::new(RegistrationAuthProvider {
            fail_first: true,
            stall_first,
            ..Default::default()
        });
        let mut client = EnvironmentRegistryClient::new(server.uri(), provider.clone())?;
        client.connect_timeout = Duration::from_secs(1);
        let response = timeout(
            Duration::from_secs(10),
            client.register_environment_with_retry(
                ENVIRONMENT_ID,
                &NoiseChannelIdentity::generate()?.public_key(),
            ),
        )
        .await??;
        assert_eq!(response.environment_id, ENVIRONMENT_ID);
        assert_eq!(provider.calls.load(Ordering::Relaxed), 2);
        server.verify().await;
    }
    Ok(())
}

struct RetryObserved(Arc<Notify>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RetryObserved {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "codex_exec_server::remote::registration_retry"
            && event.metadata().fields().field("retry_attempt").is_some()
        {
            self.0.notify_one();
        }
    }
}
