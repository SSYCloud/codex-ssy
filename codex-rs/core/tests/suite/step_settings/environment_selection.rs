//! Active settings keep environment selection and model changes scoped to the running turn.

use super::*;
use codex_exec_server::CreateDirectoryOptions;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ThreadLifecycleContributor;
use codex_extension_api::ThreadStartInput;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::EnvironmentCapabilityRoots;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::protocol::TurnEnvironmentSelection;
use core_test_support::submit_thread_settings;
use pretty_assertions::assert_eq;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use test_case::test_case;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::sync::oneshot;

use crate::suite::remote_env::accept_initialized_exec_server;
use crate::suite::remote_env::serve_environment_with_agents_md;

/// Holds one startup after environment selection and before the thread publishes SessionConfigured.
#[derive(Default)]
struct PauseNextThreadStart {
    pause_next: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl ThreadLifecycleContributor<Config> for PauseNextThreadStart {
    fn on_thread_start<'a>(
        &'a self,
        _input: ThreadStartInput<'a, Config>,
    ) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if self.pause_next.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
        })
    }
}

async fn check_connection_events_for_active_selection(scheduler_idle: Arc<Notify>) -> Result<()> {
    let server = start_mock_server().await;
    mount_sse_sequence(
        &server,
        vec![
            paused_response("temporary", "pause-temporary"),
            sse_completed("temporary-done"),
            paused_response("restored", "pause-restored"),
            sse_completed("restored-done"),
        ],
    )
    .await;
    let startup_barrier = Arc::new(PauseNextThreadStart::default());
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    extensions.thread_lifecycle_contributor(startup_barrier.clone());
    let test = step_settings_test()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(|config| {
            config
                .features
                .enable(Feature::DeferredExecutor)
                .expect("enable deferred executors for the test");
        })
        .build_with_auto_env(&server)
        .await?;
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let resume_listener = TcpListener::from_std(listener.try_clone()?)?;
    let listener = TcpListener::from_std(listener)?;
    let remote_id = "watched";
    test.thread_manager
        .environment_manager()
        .upsert_environment(
            remote_id.to_string(),
            format!("ws://{}", listener.local_addr()?),
            /*connect_timeout*/ None,
        )?;
    let primary = test
        .executor_environment()
        .selection()
        .clone()
        .into_request();
    let mut remote = primary.clone();
    remote.environment_id = remote_id.to_string();
    let options = || StartThreadOptions {
        environments: Some(vec![primary.clone(), remote.clone()]),
        ..StartThreadOptions::new(test.config.clone())
    };
    let control = test.thread_manager.start_thread(options()).await?.thread;
    let thread = test.thread_manager.start_thread(options()).await?.thread;
    let turn = start_paused_turn(&thread).await?;
    apply_turn_settings(
        &thread,
        &turn.turn_id,
        TurnSettingsUpdate {
            environments: Some(vec![primary.clone()]),
            ..Default::default()
        },
    )
    .await?;

    // Connect while the remote is deselected on one thread and another is still starting.
    startup_barrier.pause_next.store(true, Ordering::SeqCst);
    let starting = test.thread_manager.start_thread(options());
    tokio::pin!(starting);
    tokio::select! {
        _ = startup_barrier.entered.notified() => {}
        result = &mut starting => {
            result?;
            anyhow::bail!("thread startup completed before the executor connected");
        }
    }
    let (ready, start) = oneshot::channel();
    let (disconnect, stop) = oneshot::channel();
    ready.send(()).expect("exec-server start receiver is alive");
    let executor = tokio::spawn(serve_environment_with_agents_md(listener, "", start, stop));
    let connection_event = |event: &EventMsg| {
        matches!(event, EventMsg::EnvironmentConnected(e) | EventMsg::EnvironmentDisconnected(e)
            if e.environment_id == remote_id)
    };
    let wait_for_connection = async |thread: &CodexThread| {
        let event = wait_for_event(thread, connection_event).await;
        assert!(
            matches!(event, EventMsg::EnvironmentConnected(_)),
            "expected {remote_id} to connect, got {event:?}"
        );
    };
    let assert_no_connection_events = async |thread: &CodexThread, message: &str| -> Result<()> {
        // Register on the sole worker so the next park follows all runnable listeners.
        let idle = Arc::clone(&scheduler_idle);
        tokio::spawn(async move { idle.notified().await }).await?;
        for _ in 0..thread.queued_event_count() {
            let event = thread.next_event().await?.msg;
            assert!(!connection_event(&event), "{message} {event:?}");
        }
        Ok(())
    };
    wait_for_connection(&control).await;
    assert_no_connection_events(&thread, "deselected executor emitted").await?;
    startup_barrier.release.notify_one();
    let started = starting
        .await
        .expect("SessionConfigured must precede executor connection events")
        .thread;
    assert_no_connection_events(&started, "startup replayed").await?;

    answer_paused_turn(&thread, &turn.turn_id).await?;
    let end_of_turn =
        |event: &EventMsg| connection_event(event) || matches!(event, EventMsg::TurnComplete(_));
    let event = wait_for_event(&thread, end_of_turn).await;
    assert!(
        matches!(event, EventMsg::TurnComplete(_)),
        "deselected executor emitted {event:?}"
    );

    // The next turn inherits the configured selection. A resumed transport should notify it once.
    thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "use the configured environments".into(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let event = wait_for_event(&thread, |event| {
        connection_event(event) || matches!(event, EventMsg::RequestUserInput(_))
    })
    .await;
    let EventMsg::RequestUserInput(turn) = event else {
        anyhow::bail!("reselecting an already connected executor replayed {event:?}");
    };
    disconnect
        .send(())
        .expect("exec-server should be connected when the test requests a disconnect");
    executor.await?;
    let _resumed_socket = accept_initialized_exec_server(resume_listener).await;
    wait_for_connection(&control).await;
    wait_for_connection(&thread).await;
    assert_no_connection_events(&thread, "duplicate connection event").await?;
    answer_paused_turn(&thread, &turn.turn_id).await?;
    wait_for_event(&thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    Ok(())
}

/// Active updates restore selected roots even when the request only names the environment.
#[test_case(false; "without roots")]
#[test_case(true; "with roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_turn_environment_selections_follow_active_updates(with_roots: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    mount_sse_sequence(
        &server,
        vec![paused_response("first", "pause"), sse_completed("second")],
    )
    .await;
    let test = step_settings_test().build_with_auto_env(&server).await?;
    let selection = test.executor_environment().selection().clone();
    let roots = if with_roots {
        vec![SelectedCapabilityRoot {
            id: "selected-root".to_string(),
            location: CapabilityRootLocation::Environment {
                environment_id: selection.environment_id.clone(),
                path: selection.cwd.clone(),
            },
        }]
    } else {
        Vec::new()
    };
    let mut thread_extension_init = ExtensionDataInit::new();
    thread_extension_init.insert(roots.clone());
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            environments: Some(vec![selection.into_request()]),
            thread_extension_init,
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?
        .thread;
    let thread = &thread;
    let turn_id = start_paused_turn(thread).await?.turn_id;
    let initial = thread
        .active_turn_environment_selections()
        .await
        .expect("running turn");
    assert_eq!(initial.len(), 1);
    assert_eq!(
        EnvironmentCapabilityRoots::collect(
            initial
                .iter()
                .map(|selection| &selection.selected_capability_roots)
        ),
        roots,
    );
    assert_eq!(
        thread.current_turn_environment_selections(&turn_id).await,
        Some(initial.clone())
    );
    assert_eq!(
        thread
            .current_turn_environment_selections("other-turn")
            .await,
        None
    );

    for environments in [vec![], initial.clone()] {
        let requested = environments
            .clone()
            .into_iter()
            .map(TurnEnvironmentSelection::into_request)
            .collect();
        apply_turn_settings(
            thread,
            &turn_id,
            TurnSettingsUpdate {
                environments: Some(requested),
                ..Default::default()
            },
        )
        .await?;
        assert_eq!(
            thread.current_turn_environment_selections(&turn_id).await,
            Some(environments)
        );
        assert_eq!(
            thread.active_turn_environment_selections().await,
            Some(initial.clone())
        );
    }

    answer_paused_turn(thread, &turn_id).await?;
    wait_for_event(thread, |event| matches!(event, EventMsg::TurnComplete(_))).await;
    assert_eq!(
        thread.current_turn_environment_selections(&turn_id).await,
        None
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_update_preserves_active_environment_and_next_turn_uses_new_selection() -> Result<()>
{
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let patch_response = |id, contents| {
        sse(vec![
            ev_response_created(id),
            ev_apply_patch_custom_tool_call(
                id,
                &format!("*** Begin Patch\n*** Add File: marker.txt\n+{contents}\n*** End Patch\n"),
            ),
            ev_completed(id),
        ])
    };
    let responses = mount_sse_sequence(
        &server,
        vec![
            paused_response("resp-a", "pause-a"),
            patch_response("active-patch", "active step"),
            sse_completed("active-done"),
            patch_response("next-turn-patch", "next turn"),
            sse_completed("next-turn-done"),
        ],
    )
    .await;
    let test = direct_tool_settings_test()
        .with_config(|config| {
            config
                .permissions
                .set_permission_profile(PermissionProfile::Disabled)
                .expect("test permissions");
            for model in &mut config.model_catalog.as_mut().expect("models").models {
                model.apply_patch_tool_type = Some(ApplyPatchToolType::Freeform);
            }
        })
        .build_with_auto_env(&server)
        .await?;
    let mut next_environment = test.executor_environment().selection().clone();
    next_environment.cwd = test.workspace_path_uri("future-environment")?;
    next_environment.workspace_roots = vec![next_environment.cwd.clone()];
    test.fs()
        .create_directory(
            &next_environment.cwd,
            CreateDirectoryOptions {
                recursive: false,
                follow_symlinks: true,
            },
            /*sandbox*/ None,
        )
        .await?;
    let next_marker = next_environment.cwd.join("marker.txt")?;

    let paused = start_paused_turn(&test.codex).await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            environments: Some(TurnEnvironmentRequests::new(
                test.config.cwd.join("future-environment"),
                vec![next_environment.into_request()],
            )),
            ..Default::default()
        },
    )
    .await?;
    apply_turn_settings(
        &test.codex,
        &paused.turn_id,
        TurnSettingsUpdate {
            model: Some(MODEL_B.to_string()),
            ..Default::default()
        },
    )
    .await?;
    answer_paused_turn(&test.codex, &paused.turn_id).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_text_turn("write in the newly selected environment")
        .await?;

    assert_eq!(
        responses
            .requests()
            .iter()
            .map(|request| request.body_json()["model"].clone())
            .collect::<Vec<_>>(),
        [MODEL_A, MODEL_B, MODEL_B, MODEL_A, MODEL_A].map(|model| json!(model)),
    );
    assert_eq!(
        (
            test.fs()
                .read_file_text(
                    &test.workspace_path_uri("marker.txt")?,
                    Default::default(),
                    /*sandbox*/ None,
                )
                .await?,
            test.fs()
                .read_file_text(&next_marker, Default::default(), /*sandbox*/ None)
                .await?,
        ),
        ("active step\n".to_string(), "next turn\n".to_string()),
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inherited_permission_update_applies_to_the_next_turn_not_the_next_step() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let server = start_mock_server().await;
    let responses = mount_sse_sequence(
        &server,
        vec![
            paused_response("before-permission-update", "pause"),
            sse_completed("current-turn-done"),
            sse_completed("next-turn-done"),
        ],
    )
    .await;
    let test = direct_tool_settings_test()
        .with_config(|config| {
            config
                .permissions
                .set_permission_profile(PermissionProfile::read_only())
                .expect("set restricted thread permissions");
        })
        .build_with_auto_env(&server)
        .await?;

    let paused = start_paused_turn(&test.codex).await?;
    submit_thread_settings(
        &test.codex,
        ThreadSettingsOverrides {
            permission_profile: Some(PermissionProfile::Disabled),
            ..Default::default()
        },
    )
    .await?;
    // Recreate the inherited selection after saving future permissions; it must use this turn's.
    let mut inherited = test.executor_environment().selection().clone();
    inherited.workspace_roots.clear();
    apply_turn_settings(
        &test.codex,
        &paused.turn_id,
        TurnSettingsUpdate {
            environments: Some(vec![inherited.into_request()]),
            ..Default::default()
        },
    )
    .await?;
    answer_paused_turn(&test.codex, &paused.turn_id).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.submit_text_turn("start the next turn").await?;

    let unrestricted = responses
        .requests()
        .iter()
        .map(|request| {
            let filesystem = request
                .message_input_texts("user")
                .into_iter()
                .rfind(|text| text.contains("<filesystem>"))
                .expect("model request includes filesystem permissions");
            filesystem.contains("<file_system type=\"unrestricted\"")
        })
        .collect::<Vec<_>>();
    assert_eq!(unrestricted, [false, false, true]);
    Ok(())
}
