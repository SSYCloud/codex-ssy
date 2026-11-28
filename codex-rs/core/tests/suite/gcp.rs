use anyhow::Result;
use codex_core::TurnInputRequest;
use codex_model_provider_info::GCP_PROVIDER_ID;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;

use super::client::ProviderAuthCommandFixture;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_vertex_credentials_explain_how_to_reauthenticate() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_response_created("unused-response"),
            responses::ev_completed("unused-response"),
        ]),
    )
    .await;
    let auth_fixture = ProviderAuthCommandFixture::new(&[])?;
    let mut provider = ModelProviderInfo::create_gcp_provider();
    provider.base_url = Some(format!(
        "{}/v1/projects/example-project/locations/global/publishers/openai/v1",
        server.uri()
    ));
    provider.auth = Some(auth_fixture.auth());

    let test = test_codex()
        .with_model("vertex-test-model")
        .with_config(move |config| {
            config.model_provider_id = GCP_PROVIDER_ID.to_string();
            config.model_provider = provider;
        })
        .build_with_auto_env(&server)
        .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "say hello".into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let EventMsg::Error(error) =
        wait_for_event(&test.codex, |event| matches!(event, EventMsg::Error(_))).await
    else {
        unreachable!();
    };
    assert_eq!(
        error.message,
        "Google Cloud credentials are unavailable or expired. Run \
`gcloud auth application-default login` to reauthenticate."
    );
    assert!(response.requests().is_empty());

    Ok(())
}
