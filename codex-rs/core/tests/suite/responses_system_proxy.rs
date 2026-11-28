use anyhow::Result;
use codex_features::Feature;
use codex_models_manager::bundled_models_response;
use core_test_support::responses;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::process::Command;
use wiremock::MockServer;

const SYSTEM_PROXY_TEST_SUBPROCESS_ENV_VAR: &str = "CODEX_SYSTEM_PROXY_TEST_SUBPROCESS";
const TEST_NAME: &str =
    "suite::responses_system_proxy::regular_responses_turn_honors_respect_system_proxy";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_beta_header_tracks_system_proxy_opt_in() -> Result<()> {
    skip_if_no_network!(Ok(()));

    for enabled in [false, true] {
        let server = MockServer::start().await;
        let response = responses::mount_sse_once(
            &server,
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
        )
        .await;
        let mut builder = test_codex().with_config(move |config| {
            config
                .features
                .set_enabled(Feature::RespectSystemProxy, enabled)
                .expect("test config should allow feature update");
            config.respect_system_proxy = enabled;
        });
        let test = builder.build_with_auto_env(&server).await?;
        test.submit_turn("hello").await?;

        let request = response.single_request();
        let beta_features = request.header("x-codex-beta-features").unwrap_or_default();
        assert_eq!(
            beta_features
                .split(',')
                .any(|feature| feature == "respect_system_proxy"),
            enabled,
        );
    }

    Ok(())
}
