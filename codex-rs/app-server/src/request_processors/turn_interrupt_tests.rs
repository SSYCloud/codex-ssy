#![cfg(test)]

//! Checks interrupt replies against the order in which the client sees terminal events.

use super::*;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::TurnLifecycleContributor;
use codex_extension_api::TurnStartInput;
use codex_extension_api::TurnStopInput;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::sync::Notify;

#[test]
fn late_completion_keeps_a_finished_review_delegate_ineligible_for_interrupt() {
    let mut state = ThreadState::default();
    let event = |kind, id| serde_json::from_value(json!({"type": kind, "turn_id": id})).unwrap();
    state.track_current_turn_event("previous", &event("turn_started", "previous"));
    state.track_current_turn_event("review", &event("turn_started", "delegate"));
    assert_eq!(
        interrupt_terminal_turn_id(&state, "delegate"),
        Some("review")
    );
    for id in ["review", "previous"] {
        state.track_current_turn_event(id, &event("turn_complete", id));
        state.take_turn_summary(id);
    }
    assert_eq!(interrupt_terminal_turn_id(&state, "delegate"), None);
}

#[derive(Default)]
struct TerminalGates {
    parent: std::sync::OnceLock<String>,
    delegate_start: Notify,
    run_delegate: Notify,
    stopped: Notify,
    finish: Notify,
}

impl TurnLifecycleContributor for TerminalGates {
    fn on_turn_start<'a>(&'a self, input: TurnStartInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            if self
                .parent
                .get()
                .is_some_and(|id| id != input.thread_store.level_id())
            {
                self.delegate_start.notify_one();
                self.run_delegate.notified().await;
            }
        })
    }

    fn on_turn_stop<'a>(&'a self, _: TurnStopInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async {
            self.stopped.notify_one();
            self.finish.notified().await;
        })
    }
}
