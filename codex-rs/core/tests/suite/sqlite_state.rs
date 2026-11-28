use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::UserInput;
use codex_thread_store::ThreadMetadataPatch;
use core_test_support::responses;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::ev_web_search_call_done;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::Arc;
use tokio::time::Duration;
use tracing_subscriber::prelude::*;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_creator_survives_resume_and_forks_use_current_auth() -> Result<()> {
    use base64::Engine;

    let server = start_mock_server().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(
                    responses::sse(vec![ev_response_created("resp"), ev_completed("resp")]),
                    "text/event-stream",
                ),
        )
        .mount(&server)
        .await;
    let chatgpt_auth = |user_id: &str, account_id: &str| {
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({"https://api.openai.com/auth": {"chatgpt_user_id": user_id}}).to_string(),
        );
        CodexAuth::from_external_chatgpt_tokens(
            &format!("e30.{claims}.sig"),
            account_id,
            /*chatgpt_plan_type*/ None,
        )
    };
    for auth in [
        chatgpt_auth("creator-user", "creator-account")?,
        CodexAuth::from_api_key("test"),
    ] {
        let expected_creator = (auth.get_chatgpt_user_id(), auth.get_account_id());
        let mut builder = test_codex().with_auth(auth).with_config(|config| {
            config
                .features
                .enable(Feature::Sqlite)
                .expect("enable SQLite");
        });
        let test = builder.build_with_auto_env(&server).await?;
        test.submit_turn("persist creator").await?;
        let thread_id = test.session_configured.thread_id;
        let rollout_path = test.codex.rollout_path().expect("rollout path");
        test.codex.shutdown_and_wait().await?;
        let meta = codex_rollout::read_session_meta_line(&rollout_path)
            .await?
            .meta;
        let stored = test
            .codex
            .state_db()
            .expect("SQLite")
            .get_thread(thread_id)
            .await?
            .expect("thread");
        assert_eq!(
            (meta.creator_user_id, meta.creator_account_id),
            expected_creator
        );
        assert_eq!(
            (stored.creator_user_id, stored.creator_account_id),
            expected_creator
        );

        let mut resume_builder = test_codex()
            .with_auth(chatgpt_auth("resuming-user", "resuming-account")?)
            .with_config(|config| {
                config
                    .features
                    .enable(Feature::Sqlite)
                    .expect("enable SQLite");
            });
        let resumed = resume_builder
            .resume(&server, test.home.clone(), rollout_path.clone())
            .await?;
        resumed.submit_turn("resume under another account").await?;
        resumed.codex.shutdown_and_wait().await?;
        let meta = codex_rollout::read_session_meta_line(&rollout_path)
            .await?
            .meta;
        let stored = resumed
            .codex
            .state_db()
            .expect("SQLite")
            .get_thread(thread_id)
            .await?
            .expect("thread");
        assert_eq!(
            (meta.creator_user_id, meta.creator_account_id),
            expected_creator
        );
        assert_eq!(
            (stored.creator_user_id, stored.creator_account_id),
            expected_creator
        );

        let fork = resumed
            .thread_manager
            .fork_legacy_thread(
                codex_core::ForkSnapshot::Interrupted,
                StartThreadOptions::new(resumed.config.clone()),
                rollout_path,
            )
            .await?;
        fork.thread
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "persist fork".to_string(),
                text_elements: Vec::new(),
            }]))
            .await?;
        wait_for_event(&fork.thread, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
        let fork_path = fork.thread.rollout_path().expect("fork rollout");
        fork.thread.shutdown_and_wait().await?;
        let meta = codex_rollout::read_session_meta_line(&fork_path)
            .await?
            .meta;
        let stored = fork
            .thread
            .state_db()
            .expect("SQLite")
            .get_thread(fork.thread_id)
            .await?
            .expect("fork");
        let expected_fork = (
            Some("resuming-user".to_string()),
            Some("resuming-account".to_string()),
        );
        assert_eq!(
            (meta.creator_user_id, meta.creator_account_id),
            expected_fork
        );
        assert_eq!(
            (stored.creator_user_id, stored.creator_account_id),
            expected_fork
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_thread_is_recorded_in_state_db() -> Result<()> {
    let server = start_mock_server().await;
    let mut builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::Sqlite)
            .expect("test config should allow feature update");
    });
    let test = builder.build(&server).await?;

    let thread_id = test.session_configured.thread_id;
    let rollout_path = test.codex.rollout_path().expect("rollout path");
    let db_path = test.config.sqlite.state_db_path();

    for _ in 0..100 {
        if tokio::fs::try_exists(&db_path).await.unwrap_or(false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let db = test.codex.state_db().expect("state db enabled");
    assert!(
        !rollout_path.exists(),
        "fresh thread rollout should not be materialized before first user message"
    );

    let initial_metadata = db.get_thread(thread_id).await?;
    assert!(
        initial_metadata.is_none(),
        "fresh thread should not be recorded in state db before first user message"
    );

    test.submit_turn("materialize rollout").await?;

    let mut metadata = None;
    for _ in 0..100 {
        metadata = db.get_thread(thread_id).await?;
        if metadata.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let metadata = metadata.expect("thread should exist in state db");
    assert_eq!(metadata.id, thread_id);
    assert_eq!(metadata.rollout_path, rollout_path.to_path_buf());
    assert!(
        rollout_path.exists(),
        "rollout should be materialized after first user message"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_metadata_is_persisted_on_first_turn() -> Result<()> {
    let server = start_mock_server().await;
    let _mock = mount_sse_once(
        &server,
        responses::sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let mut builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::Sqlite)
            .expect("test config should allow feature update");
    });
    let test = builder.build_with_auto_env(&server).await?;
    let thread_id = test.thread_manager.reserve_thread_id();
    test.thread_store
        .stage_pending_thread_metadata(
            thread_id,
            ThreadMetadataPatch {
                name: Some(Some("staged-name".to_string())),
                model_provider: Some("staged-provider".to_string()),
                ..Default::default()
            },
        )
        .await?;
    let mut options = StartThreadOptions::new(test.config.clone());
    options.reserved_thread_id = Some(thread_id);
    let started = test.thread_manager.start_thread(options).await?;

    started
        .thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "persist staged metadata".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    wait_for_event(&started.thread, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let db = test.codex.state_db().expect("state db enabled");
    let metadata = db
        .get_thread(started.thread_id)
        .await?
        .expect("thread should exist in state db");
    let thread = started
        .thread
        .read_thread(
            /*include_archived*/ false, /*include_history*/ false,
        )
        .await?;
    assert_eq!(thread.name.as_deref(), Some("staged-name"));
    assert_eq!(metadata.model_provider, test.config.model_provider_id);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_messages_persist_in_state_db() -> Result<()> {
    let server = start_mock_server().await;
    mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
            responses::sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
        ],
    )
    .await;

    let mut builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::Sqlite)
            .expect("test config should allow feature update");
    });
    let test = builder.build(&server).await?;

    let db_path = test.config.sqlite.state_db_path();
    for _ in 0..100 {
        if tokio::fs::try_exists(&db_path).await.unwrap_or(false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    test.submit_turn("hello from sqlite").await?;
    test.submit_turn("another message").await?;

    let db = test.codex.state_db().expect("state db enabled");
    let thread_id = test.session_configured.thread_id;

    let mut metadata = None;
    for _ in 0..100 {
        metadata = db.get_thread(thread_id).await?;
        if metadata
            .as_ref()
            .map(|entry| entry.first_user_message.is_some())
            .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let metadata = metadata.expect("thread should exist in state db");
    assert!(metadata.first_user_message.is_some());

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_search_marks_thread_memory_mode_polluted_when_configured() -> Result<()> {
    let server = start_mock_server().await;
    mount_sse_sequence(
        &server,
        vec![responses::sse(vec![
            ev_response_created("resp-1"),
            ev_web_search_call_done("ws-1", "completed", "weather seattle"),
            ev_completed("resp-1"),
        ])],
    )
    .await;

    let mut builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::Sqlite)
            .expect("test config should allow feature update");
        config.memories.disable_on_external_context = true;
    });
    let test = builder.build(&server).await?;
    let db = test.codex.state_db().expect("state db enabled");
    let thread_id = test.session_configured.thread_id;

    test.submit_turn("search the web").await?;

    let mut memory_mode = None;
    for _ in 0..100 {
        memory_mode = db.get_thread_memory_mode(thread_id).await?;
        if memory_mode.as_deref() == Some("polluted") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(memory_mode.as_deref(), Some("polluted"));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn tool_call_logs_include_thread_id() -> Result<()> {
    let server = start_mock_server().await;
    let call_id = "call-1";
    let args = json!({
        "cmd": "echo hello",
        "yield_time_ms": 1_000,
        "login": false,
    });
    let args_json = serde_json::to_string(&args)?;
    mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                ev_response_created("resp-1"),
                ev_function_call(call_id, "exec_command", &args_json),
                ev_completed("resp-1"),
            ]),
            responses::sse(vec![ev_completed("resp-2")]),
        ],
    )
    .await;

    let mut builder = test_codex().with_config(|config| {
        config
            .features
            .enable(Feature::Sqlite)
            .expect("test config should allow feature update");
    });
    let test = builder.build(&server).await?;
    let db = test.codex.state_db().expect("state db enabled");
    let expected_thread_id = test.session_configured.thread_id.to_string();

    test.submit_turn("run a shell command").await?;

    let log_db_layer =
        codex_state::log_db::start(db.clone(), Arc::new(codex_feedback::CodexFeedback::new()));
    let subscriber = tracing_subscriber::registry().with(log_db_layer.clone());
    let dispatch = tracing::Dispatch::new(subscriber);
    tracing::dispatcher::with_default(&dispatch, || {
        let span = tracing::info_span!("test_log_span", thread_id = %expected_thread_id);
        let _entered = span.enter();
        tracing::info!("ToolCall: exec_command {{\"cmd\":\"echo hello\"}}");
    });
    log_db_layer.flush().await;

    let logs_path = test.config.sqlite.home().join("logs_2.sqlite");
    assert_eq!(db.sqlite().logs_db_path(), logs_path);
    assert!(logs_path.is_file());

    let mut found = None;
    for _ in 0..80 {
        let query = codex_state::LogQuery {
            descending: true,
            limit: Some(20),
            ..Default::default()
        };
        let rows = db.query_logs(&query).await?;
        if let Some(row) = rows.into_iter().find(|row| {
            row.message
                .as_deref()
                .is_some_and(|m| m.contains("ToolCall:"))
        }) {
            let thread_id = row.thread_id;
            let message = row.message;
            found = Some((thread_id, message));
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let (thread_id, message) = found.expect("expected ToolCall log row");
    assert_eq!(thread_id, Some(expected_thread_id));
    assert!(
        message
            .as_deref()
            .is_some_and(|text| text.contains("ToolCall:")),
        "expected ToolCall message, got {message:?}"
    );

    Ok(())
}
