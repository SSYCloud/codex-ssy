//! Capability discovery stays within the environments captured by the current turn.

use super::*;
use codex_history::InitialHistory;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionMetaLine;
use codex_protocol::protocol::TurnEnvironmentRequests;
use pretty_assertions::assert_eq;
use test_case::test_case;

/// Roots supplied at startup or loaded from history work again when their environment is reselected.
#[test_case(false; "api roots")]
#[test_case(true; "saved roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_capability_roots_survive_environment_reselection(
    from_history: bool,
) -> Result<()> {
    let server = start_mock_server().await;
    let observed_roots = Arc::new(Mutex::new(Vec::new()));
    let mut extensions = ExtensionRegistryBuilder::new();
    extensions.prompt_contributor(Arc::new(ReadyCapabilityRootsTestExtension {
        observed_roots: Some(Arc::clone(&observed_roots)),
    }));
    let test = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config
                .features
                .enable(Feature::ExecutorCapabilityDiscovery)
                .expect("enable discovery");
        })
        .build_with_auto_env(&server)
        .await?;
    let selection = test
        .codex
        .environment_selections()
        .await
        .into_iter()
        .next()
        .context("selected environment")?;
    let roots = vec![SelectedCapabilityRoot {
        id: "selected-root".to_string(),
        location: CapabilityRootLocation::Environment {
            environment_id: selection.environment_id.clone(),
            path: selection.cwd.clone(),
        },
    }];
    let mut thread_extension_init = ExtensionDataInit::new();
    let initial_history = if from_history {
        InitialHistory::Forked(vec![RolloutItem::SessionMeta(Box::new(SessionMetaLine {
            meta: SessionMeta {
                selected_capability_roots: roots.clone(),
                ..SessionMeta::default()
            },
            git: None,
        }))])
    } else {
        thread_extension_init.insert(roots.clone());
        InitialHistory::New
    };
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            environments: Some(vec![selection.clone().into_request()]),
            initial_history,
            thread_extension_init,
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?
        .thread;
    let response_mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_completed("selected")]),
            sse(vec![ev_completed("removed")]),
            sse(vec![ev_completed("reselected")]),
        ],
    )
    .await;
    // Observe the startup selection before a settings update can rebuild it.
    for environment_requests in [None, Some(Vec::new()), Some(vec![selection.into_request()])] {
        thread
            .start_or_steer_turn(
                TurnInputRequest::user_input(vec![UserInput::Text {
                    text: "continue".to_string(),
                    text_elements: Vec::new(),
                }])
                .with_thread_settings(ThreadSettingsOverrides {
                    environments: environment_requests.map(|requests| {
                        TurnEnvironmentRequests::new(test.config.cwd.clone(), requests)
                    }),
                    ..Default::default()
                }),
            )
            .await?;
        wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    }
    let mut actual_roots = observed_roots.lock().expect("observed roots").clone();
    // Prompt contributors can run more than once per turn.
    actual_roots.dedup();
    assert_eq!(actual_roots, vec![roots.clone(), Vec::new(), roots]);
    assert_eq!(response_mock.requests().len(), 3);
    Ok(())
}
