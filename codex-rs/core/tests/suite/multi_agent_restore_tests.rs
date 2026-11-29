//! Exercises read overlap, ordered identities, and revision-aware history on cold V2 resumes.

use codex_history::RolloutItem;
use codex_protocol::ThreadId;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_thread_store::AppendThreadItemsParams;
use codex_thread_store::ArchiveThreadParams;
use codex_thread_store::CreateThreadParams;
use codex_thread_store::DeleteThreadParams;
use codex_thread_store::ListThreadsParams;
use codex_thread_store::LoadThreadHistoryParams;
use codex_thread_store::PersistContext;
use codex_thread_store::ReadThreadByRolloutPathParams;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::ResumeThreadParams;
use codex_thread_store::StoredModelContext;
use codex_thread_store::StoredThread;
use codex_thread_store::StoredThreadHistory;
use codex_thread_store::ThreadPage;
use codex_thread_store::ThreadStore;
use codex_thread_store::ThreadStoreError;
use codex_thread_store::ThreadStoreFuture;
use codex_thread_store::ThreadStoreResult;
use codex_thread_store::UpdateThreadMetadataParams;
use serde_json::json;
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

const LATE_EDIT: &str = "Durable edit after the child history snapshot";

struct GatedChildMetadataStore {
    inner: Arc<dyn ThreadStore>,
    gates: Mutex<HashMap<ThreadId, oneshot::Receiver<()>>>,
    failed_child: ThreadId,
    edited_child: ThreadId,
    started: mpsc::UnboundedSender<ThreadId>,
    completed: mpsc::UnboundedSender<ThreadId>,
}

macro_rules! delegate_store_methods {
    ($(fn $name:ident($param:ident: $params:ty) -> $result:ty;)*) => {
        $(fn $name(&self, $param: $params) -> ThreadStoreFuture<'_, $result> {
            self.inner.$name($param)
        })*
    };
}

impl ThreadStore for GatedChildMetadataStore {
    fn model_ids(&self) -> ThreadStoreResult<Arc<dyn codex_state::SessionModelIdStore>> {
        self.inner.model_ids()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn default_history_mode(&self) -> ThreadHistoryMode {
        self.inner.default_history_mode()
    }

    delegate_store_methods! {
        fn create_thread(params: CreateThreadParams) -> ();
        fn append_items(params: AppendThreadItemsParams) -> ();
        fn flush_thread(thread_id: ThreadId) -> ();
        fn shutdown_thread(thread_id: ThreadId) -> ();
        fn discard_thread(thread_id: ThreadId) -> ();
        fn load_history(params: LoadThreadHistoryParams) -> StoredThreadHistory;
        fn load_latest_model_context(params: LoadThreadHistoryParams) -> StoredModelContext;
        fn read_thread_by_rollout_path(params: ReadThreadByRolloutPathParams) -> StoredThread;
        fn list_threads(params: ListThreadsParams) -> ThreadPage;
        fn update_thread_metadata(params: UpdateThreadMetadataParams) -> Option<StoredThread>;
        fn archive_thread(params: ArchiveThreadParams) -> ();
        fn unarchive_thread(params: ArchiveThreadParams) -> StoredThread;
        fn delete_thread(params: DeleteThreadParams) -> ();
    }

    fn resume_thread(
        &self,
        params: ResumeThreadParams,
    ) -> ThreadStoreFuture<'_, Arc<Vec<RolloutItem>>> {
        Box::pin(async move {
            assert!(
                params.history_revision.is_some(),
                "core must forward the revision"
            );
            let supplied = params.history.as_ref().expect("preloaded history");
            let unchanged = self.inner.resume_thread(params.clone()).await?;
            assert!(Arc::ptr_eq(supplied, &unchanged));
            if params.thread_id != self.edited_child {
                return Ok(unchanged);
            }

            // Commit an edit after core preloads history, before its writer acquisition finishes.
            let edit: ResponseItem = serde_json::from_value(json!({
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": LATE_EDIT}],
            }))
            .expect("late user message");
            self.inner
                .append_items(AppendThreadItemsParams {
                    thread_id: params.thread_id,
                    items: vec![RolloutItem::ResponseItem(edit.into())],
                })
                .await?;
            self.inner.shutdown_thread(params.thread_id).await?;
            let refreshed = self.inner.resume_thread(params).await?;
            assert!(!Arc::ptr_eq(&unchanged, &refreshed));
            Ok(refreshed)
        })
    }

    fn persist_thread(
        &self,
        thread_id: ThreadId,
        context: PersistContext,
    ) -> ThreadStoreFuture<'_, ()> {
        self.inner.persist_thread(thread_id, context)
    }

    fn read_thread(&self, params: ReadThreadParams) -> ThreadStoreFuture<'_, StoredThread> {
        Box::pin(async move {
            let thread_id = params.thread_id;
            let gate = self
                .gates
                .lock()
                .expect("child read gates")
                .remove(&thread_id);
            let Some(gate) = gate else {
                return self.inner.read_thread(params).await;
            };
            assert!(!params.include_history, "restoration only reads metadata");
            self.started.send(thread_id).expect("read started receiver");
            gate.await.expect("release child read");

            let result = if thread_id == self.failed_child {
                Err(ThreadStoreError::Internal {
                    message: "injected child metadata failure".to_owned(),
                })
            } else {
                self.inner.read_thread(params).await.map(|mut thread| {
                    // Only one child can register this path, exposing which result is applied first.
                    thread.agent_path = Some("/root/restored".to_owned());
                    thread
                })
            };
            self.completed
                .send(thread_id)
                .expect("read completed receiver");
            result
        })
    }
}
