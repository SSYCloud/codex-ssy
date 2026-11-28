#![cfg(test)]

use codex_extension_api::ToolFinishInput;
use codex_extension_api::ToolLifecycleContributor;
use codex_extension_api::ToolLifecycleFuture;
use codex_extension_api::ToolStartInput;
use tokio::sync::Notify;

#[derive(Default)]
struct CallbackGate {
    entered: Notify,
    release: Notify,
}

impl ToolLifecycleContributor for CallbackGate {
    fn on_tool_start<'a>(&'a self, input: ToolStartInput<'a>) -> ToolLifecycleFuture<'a> {
        Box::pin(async move {
            self.entered.notify_one();
            self.release.notified().await;
            if matches!(
                input.source,
                codex_extension_api::ToolCallSource::CodeMode { .. }
            ) {
                panic!("dispatch unwound");
            }
        })
    }

    fn on_tool_finish<'a>(&'a self, _input: ToolFinishInput<'a>) -> ToolLifecycleFuture<'a> {
        Box::pin(async {
            self.entered.notify_one();
            self.release.notified().await;
        })
    }
}
