//! Keeps the tool stable across unavailable attachments and reports lost executor connections.

use super::*;

/// The tool stays visible and reports the unavailable endpoint when called.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_file_remains_available_with_unavailable_attachment() -> Result<()> {
    use codex_protocol::protocol::TurnEnvironmentSelection;

    let server = start_mock_server().await;
    let mut extensions = ExtensionRegistryBuilder::new();
    codex_multi_env_copy_file::install(&mut extensions);
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .build_with_auto_env(&server)
        .await?;
    let manager = test.thread_manager.environment_manager();
    manager.upsert_environment(
        "unavailable".to_string(),
        "ws://127.0.0.1:0".to_string(),
        /*connect_timeout*/ None,
    )?;
    assert!(
        manager
            .get_environment("unavailable")
            .context("attached environment")?
            .wait_until_ready()
            .await
            .is_err()
    );
    let primary = test.executor_environment().selection().clone();
    let mut calls = Vec::new();
    for (id, source, target) in [
        (
            "source-offline",
            "unavailable",
            primary.environment_id.as_str(),
        ),
        (
            "target-offline",
            primary.environment_id.as_str(),
            "unavailable",
        ),
    ] {
        calls.push(ev_function_call_with_namespace(
            id,
            "functions",
            "multi_env_copy_file",
            &json!({
                "source_environment_id": source,
                "source_path": primary.cwd.join("source.bin")?.inferred_native_path_string(),
                "target_environment_id": target,
                "target_path": primary.cwd.join("target.bin")?.inferred_native_path_string(),
            })
            .to_string(),
        ));
    }
    calls.push(ev_completed("unavailable-copies"));
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(calls),
            sse(vec![
                ev_assistant_message("done", "done"),
                ev_completed("done"),
            ]),
        ],
    )
    .await;
    test.submit_turn_with_environments(
        "Try copying to and from the unavailable environment.",
        Some(vec![
            primary.clone(),
            TurnEnvironmentSelection {
                selected_capability_roots: Default::default(),
                environment_id: "unavailable".to_string(),
                cwd: primary.cwd.clone(),
                workspace_roots: vec![primary.cwd],
                config: EnvironmentConfigState::FromThread,
            },
        ]),
    )
    .await?;
    let requests = mock.requests();
    let request = &requests[0];
    assert!(
        request.body_json()["tools"]
            .as_array()
            .context("tools")?
            .iter()
            .any(|tool| tool["name"] == "multi_env_copy_file")
            || request
                .tool_by_name("functions", "multi_env_copy_file")
                .is_some()
    );
    insta::assert_json_snapshot!(
        "unavailable_endpoints",
        json!({
            "source": mock.function_call_output_text("source-offline").context("source error")?,
            "target": mock.function_call_output_text("target-offline").context("target error")?,
        })
    );
    Ok(())
}
