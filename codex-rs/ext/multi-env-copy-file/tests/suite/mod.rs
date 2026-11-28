//! Covers opt-in file copying, argument validation, and independent endpoint permissions.

use anyhow::Context;
use anyhow::Result;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_protocol::protocol::EnvironmentConfigState;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use serde_json::json;
use std::sync::Arc;
use test_case::test_case;

mod connectivity;

/// Host registration controls visibility, even before a turn selects any environments.
#[test_case(false, true; "disabled_by_default")]
#[test_case(true, false; "no_environments")]
#[test_case(true, true; "one_environment")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_file_is_opt_in(enabled: bool, attach_environment: bool) -> Result<()> {
    let server = start_mock_server().await;
    let mut extensions = ExtensionRegistryBuilder::new();
    if enabled {
        codex_multi_env_copy_file::install(&mut extensions);
    }
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&server)
        .await?;
    let selections = attach_environment
        .then(|| test.executor_environment().selection().clone())
        .into_iter()
        .collect();
    let mock = core_test_support::responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("done", "done"),
            ev_completed("done-response"),
        ]),
    )
    .await;
    test.submit_turn_with_environments("List available tools.", Some(selections))
        .await?;
    let request = mock.single_request();
    let body = request.body_json();
    assert_eq!(
        body["tools"]
            .as_array()
            .context("tools")?
            .iter()
            .any(|tool| tool["name"] == "multi_env_copy_file")
            || request
                .tool_by_name("functions", "multi_env_copy_file")
                .is_some(),
        enabled
    );
    Ok(())
}
