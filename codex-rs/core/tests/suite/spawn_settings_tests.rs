//! Spawn reports captured child settings even when the runtime leaves the manager during startup.

use super::*;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::TurnLifecycleContributor;
use codex_extension_api::TurnStartInput;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use tokio::sync::oneshot;

type RemovedChild = (ThreadId, Arc<CodexThread>);

struct RemoveChildOnTurnStart {
    context: OnceLock<(Weak<ThreadManager>, ThreadId)>,
    removed: Mutex<Option<oneshot::Sender<RemovedChild>>>,
}

impl TurnLifecycleContributor for RemoveChildOnTurnStart {
    fn on_turn_start<'a>(&'a self, input: TurnStartInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            let (manager, root_thread_id) = self.context.get().expect("test context initialized");
            let thread_id = ThreadId::from_string(input.thread_store.level_id())
                .expect("thread store has a thread ID");
            if thread_id == *root_thread_id {
                return;
            }

            // V1 spawn awaits this callback before accepting the child's initial input, so
            // the manager lookup is guaranteed to fail before the spawn tool reports settings.
            let child = manager
                .upgrade()
                .expect("test manager is alive")
                .remove_thread(&thread_id)
                .await
                .expect("spawn registered the child");
            assert!(
                self.removed
                    .lock()
                    .expect("removed child sender lock")
                    .take()
                    .expect("only one child starts")
                    .send((thread_id, child))
                    .is_ok()
            );
        })
    }
}
