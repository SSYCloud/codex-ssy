use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_mock_responses_server_repeating_assistant;
use codex_app_server_protocol::ClientRequest;
use codex_protocol::ThreadId;
use codex_protocol::models::BaseInstructions;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadMemoryMode;
use codex_protocol::realtime::RealtimeItem;
use codex_protocol::realtime::RealtimeItemContent;
use codex_protocol::realtime::RealtimeTranscriptRole;
use codex_rollout::RolloutItem;
use codex_thread_store::CreateThreadParams;
use codex_thread_store::ForkBoundary;
use codex_thread_store::LiveThread;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::LocalThreadStoreConfig;
use codex_thread_store::PersistContext;
use codex_thread_store::PrepareForkParams;
use codex_thread_store::ThreadPersistenceMetadata;
use codex_thread_store::ThreadStore;
use codex_utils_absolute_path::test_support::PathExt;
use pretty_assertions::assert_eq;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

async fn local_store(codex_home: &Path) -> Result<LocalThreadStore> {
    let sqlite = codex_state::SqliteConfig::new_for_testing(codex_home.abs());
    let state_db =
        codex_state::StateRuntime::init(sqlite.clone(), "mock_provider".to_string()).await?;
    Ok(LocalThreadStore::new(
        LocalThreadStoreConfig {
            codex_home: codex_home.to_path_buf(),
            sqlite,
            default_model_provider_id: "mock_provider".to_string(),
        },
        Some(state_db),
    ))
}

fn create_params(codex_home: &Path, thread_id: ThreadId) -> CreateThreadParams {
    CreateThreadParams {
        attached_thread: false,
        creator_user_id: None,
        creator_account_id: None,
        session_id: thread_id.into(),
        thread_id,
        extra_config: None,
        forked_from_id: None,
        parent_thread_id: None,
        source: SessionSource::Cli,
        thread_source: None,
        originator: "test_originator".to_string(),
        base_instructions: BaseInstructions::default(),
        dynamic_tools: Vec::new(),
        selected_capability_roots: Vec::new(),
        multi_agent_version: None,
        history_mode: ThreadHistoryMode::Paginated,
        history_base: None,
        inherited_history_visibility: Default::default(),
        subagent_history_start_ordinal: None,
        initial_window_id: codex_protocol::ContextWindowId::new_uuid_v7(),
        runtime_workspace_roots: None,
        metadata: ThreadPersistenceMetadata {
            cwd: Some(codex_home.to_path_buf()),
            model_provider: "mock_provider".to_string(),
            memory_mode: ThreadMemoryMode::Enabled,
        },
    }
}

#[tokio::test]
async fn realtime_list_reads_only_frames_sealed_on_the_paginated_fork() -> Result<()> {
    let server = create_mock_responses_server_repeating_assistant("Done").await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    let store = Arc::new(local_store(codex_home.path()).await?);
    let parent_id = ThreadId::default();
    let child_id = ThreadId::default();
    let frame = |id: &str, session: &str| RealtimeItem {
        id: id.to_owned(),
        realtime_session_id: session.to_owned(),
        observed_at_ms: Some(1_000),
        content: RealtimeItemContent::Frame {
            channels: codex_protocol::realtime::RealtimeFrameChannels {
                voice_transcript: codex_protocol::realtime::RealtimeVoiceTranscript {
                    role: RealtimeTranscriptRole::User,
                    text: session.to_owned(),
                },
            },
        },
    };
    let parent =
        LiveThread::create(store.clone(), create_params(codex_home.path(), parent_id)).await?;
    parent.persist(PersistContext::Standard).await?;
    parent
        .append_items(&[RolloutItem::RealtimeItem(frame(
            "parent-frame",
            "parent-call",
        ))])
        .await?;
    parent.flush().await?;
    parent.shutdown().await?;

    let fork = store
        .prepare_fork(PrepareForkParams {
            thread_id: parent_id,
            boundary: ForkBoundary::Latest,
        })
        .await?;
    let child = LiveThread::create(
        store,
        CreateThreadParams {
            forked_from_id: Some(fork.source_thread_id),
            history_base: fork.history_base,
            ..create_params(codex_home.path(), child_id)
        },
    )
    .await?;
    child.persist(PersistContext::Standard).await?;
    child
        .append_items(&[RolloutItem::RealtimeItem(frame(
            "child-frame",
            "child-call",
        ))])
        .await?;
    child.flush().await?;
    child.shutdown().await?;
    drop(fork);

    let mut app_server = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .without_auto_env()
        .build_initialized()
        .await?;
    for event_id in [None, Some("child-frame".to_owned())] {
        let page: codex_app_server_protocol::ThreadRealtimeListResponse = app_server
            .request(|request_id| ClientRequest::ThreadRealtimeList {
                request_id,
                params: codex_app_server_protocol::ThreadRealtimeListParams {
                    thread_id: child_id.to_string(),
                    event_id,
                    ..Default::default()
                },
            })
            .await?;
        assert_eq!(
            page.coverage,
            codex_app_server_protocol::ThreadRealtimeCoverage::Ready
        );
        assert_eq!(
            page.data
                .iter()
                .map(|entry| entry.item.id.as_str())
                .collect::<Vec<_>>(),
            ["child-frame"],
        );
    }
    Ok(())
}
