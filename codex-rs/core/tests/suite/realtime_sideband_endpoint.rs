//! Verifies that existing-call sidebands honor trusted per-call endpoint overrides,
//! fall back to the configured endpoint, and keep host header authentication separate
//! from public runtime authentication.

use anyhow::Result;
use codex_features::Feature;
use codex_features::RuntimeAuthMode;
use codex_login::AuthHeaders;
use codex_login::CodexAuth;
use codex_protocol::protocol::CodexResponseHandoffMode;
use codex_protocol::protocol::ConversationStartParams;
use codex_protocol::protocol::ConversationStartTransport;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::RealtimeAttachmentOptions;
use codex_protocol::protocol::RealtimeConversationVersion;
use codex_protocol::protocol::RealtimeExistingCallAuth;
use codex_protocol::protocol::RealtimeOutputModality;
use core_test_support::responses::start_mock_server;
use core_test_support::responses::start_websocket_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::time::Duration;
use test_case::test_case;
use tokio::sync::oneshot;
use tokio::time::timeout;

const OBSERVER_URL: &str = "https://observer.internal.api.openai.org/v1";

fn observer_params(sideband_base_url: Option<String>) -> ConversationStartParams {
    ConversationStartParams {
        client_managed_handoffs: false,
        delegation_ack_filler: None,
        flush_transcript_tail_on_session_end: false,
        codex_responses_as_items: false,
        codex_response_item_prefix: None,
        codex_response_handoff_mode: CodexResponseHandoffMode::Thinking,
        backend_reasoning_status: false,
        codex_response_handoff_channel_prefixes: None,
        model: None,
        output_modality: RealtimeOutputModality::Audio,
        include_startup_context: false,
        initial_items: Vec::new(),
        realtime_start_instructions: None,
        realtime_end_instructions: None,
        prompt: None,
        realtime_session_id: Some("observer-session".into()),
        voice_session_id: None,
        transport: Some(ConversationStartTransport::ExistingCall {
            call_id: "rtc_existing".into(),
            sideband_base_url,
        }),
        version: Some(RealtimeConversationVersion::V3),
        voice: None,
    }
}

fn observer_auth() -> CodexAuth {
    CodexAuth::Headers(AuthHeaders::new(HeaderMap::from_iter([(
        HeaderName::from_static("x-openai-actor-authorization"),
        HeaderValue::from_static("Bearer synthetic-owner-biscuit"),
    )])))
}

/// Private observers and public Realtime retain distinct auth through events, reconnect, and stop.
#[derive(Clone, Copy)]
enum RejectedObserver {
    ModelProvider,
    ApiKey,
    MissingUrl,
    NetworkPolicy,
}

/// External header admission cannot be inferred from a URL or bypass auth-kind and network policy checks.
#[test_case(RejectedObserver::ModelProvider; "untrusted destination")]
#[test_case(RejectedObserver::ApiKey; "wrong authentication kind")]
#[test_case(RejectedObserver::MissingUrl; "missing explicit route")]
#[test_case(RejectedObserver::NetworkPolicy; "destination policy denial")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observer_authentication_fails_closed(case: RejectedObserver) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let observer = start_websocket_server(vec![vec![]]).await;
    let controller = codex_http_client::NetworkPolicyController::default();
    let policy = controller.policy();
    controller.publish(
        policy.revision(),
        codex_http_client::DestinationPolicy::Unrestricted,
    );
    let auth = match case {
        RejectedObserver::ApiKey => CodexAuth::from_api_key("not-host-headers"),
        _ => observer_auth(),
    };
    let test = test_codex()
        .with_auth(auth)
        .with_config(move |config| {
            config
                .features
                .enable(Feature::RuntimeAgentInstances)
                .expect("enable runtime authentication");
            config.runtime_auth_mode = RuntimeAuthMode::DualHeader;
            if matches!(case, RejectedObserver::NetworkPolicy) {
                config.application_network_policy = policy;
            }
        })
        .build_with_auto_env(&server)
        .await?;
    if matches!(case, RejectedObserver::NetworkPolicy) {
        controller.publish(
            controller.policy().revision(),
            codex_http_client::DestinationPolicy::Restricted {
                allowed_hosts: Default::default(),
            },
        );
    }
    let (url, auth, expected) = match case {
        RejectedObserver::ModelProvider => (
            Some(OBSERVER_URL.into()),
            RealtimeExistingCallAuth::ModelProvider,
            "runtime auth does not support this OpenAI endpoint",
        ),
        RejectedObserver::ApiKey => (
            Some(observer.uri().into()),
            RealtimeExistingCallAuth::ExternalHeaders,
            "external header authentication requires header-based authentication",
        ),
        RejectedObserver::MissingUrl => (
            None,
            RealtimeExistingCallAuth::ExternalHeaders,
            "external header authentication requires an existing call with an explicit sideband URL",
        ),
        RejectedObserver::NetworkPolicy => (
            Some(observer.uri().into()),
            RealtimeExistingCallAuth::ExternalHeaders,
            "policy",
        ),
    };
    let (reply, result) = oneshot::channel();
    test.codex
        .submit(Op::RealtimeConversationAttach {
            params: observer_params(url),
            options: RealtimeAttachmentOptions {
                existing_call_auth: auth,
                ..Default::default()
            },
            reply,
        })
        .await?;
    let error = timeout(Duration::from_secs(10), result)
        .await??
        .expect_err("invalid observer authentication must fail")
        .to_string();
    assert!(error.contains(expected), "{error}");
    assert!(observer.handshakes().is_empty());
    test.codex.shutdown_and_wait().await?;
    observer.shutdown().await;
    Ok(())
}

#[derive(Clone, Copy)]
enum EndpointSelection {
    Configured,
    PerCall,
    Revoked,
}

#[test_case(EndpointSelection::Configured; "configured endpoint")]
#[test_case(EndpointSelection::PerCall; "per-call endpoint")]
#[test_case(EndpointSelection::Revoked; "policy revocation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_call_uses_selected_endpoint_and_runtime_auth(
    selection: EndpointSelection,
) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let events = vec![vec![vec![json!({
        "type": "session.started",
        "session": { "id": "rtc_existing" }
    })]]];
    let configured_endpoint = start_websocket_server(events.clone()).await;
    let call_endpoint = start_websocket_server(events).await;
    let configured_base_url = configured_endpoint.uri().to_string();
    let controller = codex_http_client::NetworkPolicyController::default();
    let policy = controller.policy();
    controller.publish(
        policy.revision(),
        codex_http_client::DestinationPolicy::Unrestricted,
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-runtime-auth",
        HeaderValue::from_static("runtime-credential"),
    );
    let mut builder = test_codex()
        .with_auth(CodexAuth::Headers(AuthHeaders::new(headers)))
        .with_config(move |config| {
            config.experimental_realtime_ws_base_url = Some(configured_base_url);
            if matches!(selection, EndpointSelection::Revoked) {
                config.application_network_policy = policy;
            }
        });
    let test = builder.build_with_auto_env(&server).await?;

    test.codex
        .submit(Op::RealtimeConversationStart(ConversationStartParams {
            client_managed_handoffs: false,
            delegation_ack_filler: None,
            flush_transcript_tail_on_session_end: false,
            codex_responses_as_items: false,
            codex_response_item_prefix: None,
            codex_response_handoff_mode: CodexResponseHandoffMode::Thinking,
            backend_reasoning_status: false,
            codex_response_handoff_channel_prefixes: None,
            model: None,
            output_modality: RealtimeOutputModality::Audio,
            include_startup_context: false,
            initial_items: Vec::new(),
            realtime_start_instructions: None,
            realtime_end_instructions: None,
            prompt: None,
            realtime_session_id: None,
            voice_session_id: None,
            transport: Some(ConversationStartTransport::ExistingCall {
                call_id: "rtc_existing".to_string(),
                sideband_base_url: match selection {
                    EndpointSelection::Configured | EndpointSelection::Revoked => None,
                    EndpointSelection::PerCall => Some(call_endpoint.uri().to_string()),
                },
            }),
            version: Some(RealtimeConversationVersion::V3),
            voice: None,
        }))
        .await?;

    wait_for_event_match(&test.codex, |event| match event {
        EventMsg::RealtimeConversationStarted(_) => Some(Ok(())),
        EventMsg::Error(error) => Some(Err(anyhow::anyhow!("{error:?}"))),
        _ => None,
    })
    .await?;

    let (selected, unused) = match selection {
        EndpointSelection::Configured | EndpointSelection::Revoked => {
            (&configured_endpoint, &call_endpoint)
        }
        EndpointSelection::PerCall => (&call_endpoint, &configured_endpoint),
    };
    let handshake = selected.single_handshake();
    assert_eq!(
        (
            handshake.uri(),
            handshake.header("x-runtime-auth"),
            handshake.header("authorization"),
        ),
        (
            "/v1/live/rtc_existing",
            Some("runtime-credential".to_string()),
            None,
        ),
    );
    assert!(unused.handshakes().is_empty());

    if matches!(selection, EndpointSelection::Revoked) {
        controller.publish(
            controller.policy().revision(),
            codex_http_client::DestinationPolicy::Restricted {
                allowed_hosts: Default::default(),
            },
        );
        let error = wait_for_event_match(&test.codex, |event| match event {
            EventMsg::RealtimeConversationRealtime(event) => match &event.payload {
                codex_protocol::protocol::RealtimeEvent::Error(message) => Some(message.clone()),
                _ => None,
            },
            _ => None,
        })
        .await;
        assert!(error.contains("revoked"), "{error}");
        // Recovery must not revive a sideband whose denial was reported as terminal.
        controller.publish(
            controller.policy().revision(),
            codex_http_client::DestinationPolicy::Unrestricted,
        );
        assert!(
            !selected
                .wait_for_handshakes(
                    /*expected*/ 2,
                    std::time::Duration::from_secs(/*secs*/ 1)
                )
                .await
        );
        assert_eq!(selected.handshakes().len(), 1);
    }

    test.codex.submit(Op::RealtimeConversationClose).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::RealtimeConversationClosed(_))
    })
    .await;
    test.codex.shutdown_and_wait().await?;
    configured_endpoint.shutdown().await;
    call_endpoint.shutdown().await;
    Ok(())
}
