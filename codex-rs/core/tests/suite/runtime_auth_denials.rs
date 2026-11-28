//! Check terminal runtime failures and credential recovery through complete turns.

use anyhow::Result;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_features::RuntimeAuthMode;
use codex_login::CodexAuth;
use codex_login::ExternalAuth;
use codex_login::ExternalAuthFuture;
use codex_login::ExternalAuthRefreshContext;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use wiremock::MockServer;

const TEST_NAME: &str =
    "suite::runtime_auth_denials::turns_stop_on_runtime_denial_but_recover_ordinary_401";
const CASES: [&str; 3] = ["revoked", "header-denial", "expired"];
const MODES: [(&str, RuntimeAuthMode); 2] = [
    ("dual", RuntimeAuthMode::DualHeader),
    ("assertion", RuntimeAuthMode::AssertionOnly),
];

#[derive(Default)]
struct Credentials {
    refreshes: AtomicUsize,
}

impl ExternalAuth for Credentials {
    fn resolve(&self) -> ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async { Ok(CodexAuth::from_api_key("key-a")) })
    }

    fn refresh(&self, _: ExternalAuthRefreshContext) -> ExternalAuthFuture<'_, CodexAuth> {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        self.resolve()
    }
}

async fn exercise_turns() -> Result<()> {
    let server = MockServer::start().await;
    for (mode_label, mode) in MODES {
        for case in CASES {
            let test = test_codex()
                .with_auth(CodexAuth::from_api_key("key-a"))
                .with_config(move |config| {
                    config.model_provider.base_url = Some("https://api.openai.com/v1".into());
                    config.model_provider.env_http_headers = None;
                    config.model_provider.supports_websockets = false;
                    config.model_provider.request_max_retries = Some(2);
                    config.model_provider.stream_max_retries = Some(2);
                    config
                        .features
                        .enable(Feature::RuntimeAgentInstances)
                        .expect("enable runtime agent instances");
                    config.runtime_auth_mode = mode;
                    config.model_catalog = Some(
                        codex_models_manager::bundled_models_response()
                            .expect("load bundled models"),
                    );
                })
                .build_with_auto_env(&server)
                .await?;
            let credentials = Arc::new(Credentials::default());
            test.thread_manager
                .auth_manager()
                .set_external_auth(credentials.clone())
                .await?;
            test.codex
                .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                    text: format!("{mode_label}-{case}"),
                    text_elements: Vec::new(),
                }]))
                .await?;
            let mut errors = Vec::new();
            let mut stream_retries = 0;
            wait_for_event(&test.codex, |event| {
                match event {
                    EventMsg::Error(error) => errors.push(error.message.clone()),
                    EventMsg::StreamError(_) => stream_retries += 1,
                    _ => {}
                }
                matches!(event, EventMsg::TurnComplete(_))
            })
            .await;
            assert_eq!(
                errors.len(),
                usize::from(case != "expired"),
                "{mode_label}-{case}"
            );
            assert_eq!(stream_retries, 0, "{mode_label}-{case}");
            assert_eq!(
                credentials.refreshes.load(Ordering::SeqCst),
                usize::from(case == "expired"),
                "{mode_label}-{case}"
            );
            test.codex.submit(Op::Shutdown).await?;
            wait_for_event(&test.codex, |event| {
                matches!(event, EventMsg::ShutdownComplete)
            })
            .await;
        }
    }
    Ok(())
}
