use codex_protocol::protocol::ThreadHistoryMode;
use codex_protocol::protocol::ThreadMemoryMode;
use codex_protocol::realtime::RealtimeItem;
use codex_protocol::realtime::RealtimeItemContent;
use codex_rollout::RolloutItem;
use codex_rollout::RolloutRecorder;
use tempfile::TempDir;
use uuid::Uuid;

use super::LocalThreadStore;
use super::test_support::test_config;
use super::test_support::write_session_file_with_history_mode;
use crate::ResumeThreadParams;
use crate::ThreadPersistenceMetadata;
use crate::ThreadStore;

/// A failed directory sync happens after the file contains the accepted input.
/// Confirming that same seal must not append another model-facing input.
/// A failed directory sync can leave the standalone hangup input in the file.
/// A retry must confirm the original batch instead of duplicating that context.
#[tokio::test]
async fn retry_after_uncertain_local_carryover_seal_does_not_append_again() {
    let home = TempDir::new().unwrap();
    let uuid = Uuid::now_v7();
    let thread_id = codex_protocol::ThreadId::from_string(&uuid.to_string()).unwrap();
    let path = write_session_file_with_history_mode(
        home.path(),
        "2025-01-03T12-00-00",
        uuid,
        ThreadHistoryMode::Paginated,
    )
    .unwrap();
    let store = LocalThreadStore::new(test_config(home.path()), /*state_db*/ None);
    store
        .resume_thread(ResumeThreadParams {
            history_revision: None,
            thread_id,
            rollout_path: Some(path.clone()),
            history: None,
            include_archived: true,
            metadata: ThreadPersistenceMetadata {
                cwd: Some(home.path().to_path_buf()),
                model_provider: "test-provider".into(),
                memory_mode: ThreadMemoryMode::Enabled,
            },
        })
        .await
        .unwrap();
    let tail = RealtimeItem {
        id: "event-tail".into(),
        realtime_session_id: "call-1".into(),
        observed_at_ms: Some(2),
        content: RealtimeItemContent::SessionInputSaved {
            reason: codex_protocol::realtime::SessionInputReason::SessionEnd,
            source_event_ids: Vec::new(),
            input_item_id: "input-tail".into(),
            input: "last words".into(),
        },
    };
    let parent = path.parent().unwrap();
    let moved = home.path().join("moved");
    std::fs::rename(parent, &moved).unwrap();
    assert!(
        store
            .seal_realtime_items(thread_id, vec![tail.clone()])
            .await
            .is_err()
    );
    std::fs::rename(&moved, parent).unwrap();
    store
        .seal_realtime_items(thread_id, vec![tail.clone()])
        .await
        .unwrap();
    let (items, _, _) = RolloutRecorder::load_rollout_items(&path).await.unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|item| matches!(item, RolloutItem::RealtimeItem(item) if item.id == tail.id))
            .count(),
        1
    );
}
