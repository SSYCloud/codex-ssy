//! Verify error hooks retain backend details without changing compaction outcomes.

use codex_extension_api::ExtensionFuture;
use codex_extension_api::TurnErrorInput;
use codex_extension_api::TurnLifecycleContributor;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::RateLimitReachedType;
use std::sync::Arc;
use std::sync::Mutex;

#[derive(Debug, PartialEq)]
struct ObservedUsageLimit {
    turn_id: String,
    error: CodexErrorInfo,
    resets_at: Option<i64>,
    limit_window_minutes: Option<u16>,
    limit_id: Option<String>,
    snapshot_resets_at: Option<i64>,
    rate_limit_reached_type: Option<RateLimitReachedType>,
}

struct ErrorRecorder(Arc<Mutex<Vec<ObservedUsageLimit>>>);

impl TurnLifecycleContributor for ErrorRecorder {
    fn on_turn_error<'a>(&'a self, input: TurnErrorInput<'a>) -> ExtensionFuture<'a, ()> {
        Box::pin(async move {
            let CodexErrorDetails::UsageLimitReached(details) = input.error_details else {
                panic!("expected usage-limit details");
            };
            let snapshot = details.rate_limits.as_ref();
            self.0
                .lock()
                .expect("usage limit records lock")
                .push(ObservedUsageLimit {
                    turn_id: input.turn_id.to_string(),
                    error: input.error,
                    resets_at: details.resets_at.map(|reset| reset.timestamp()),
                    limit_window_minutes: details.limit_window_minutes,
                    limit_id: snapshot.and_then(|snapshot| snapshot.limit_id.clone()),
                    snapshot_resets_at: snapshot
                        .and_then(|snapshot| snapshot.primary.as_ref())
                        .and_then(|window| window.resets_at),
                    rate_limit_reached_type: details.rate_limit_reached_type,
                });
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Sampling,
    ManualCompaction,
    PostTurnCompaction,
}
