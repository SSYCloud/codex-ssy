//! Real stdio callbacks retain each execution's context after it yields.

use codex_code_mode::CodeModeNestedToolCall;
use codex_code_mode::CodeModeSessionDelegate;
use codex_code_mode::NotificationFuture;
use codex_code_mode::ToolInvocationFuture;
use codex_protocol::protocol::W3cTraceContext;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct RecordingDelegate {
    contexts: mpsc::UnboundedSender<W3cTraceContext>,
    release: Notify,
    closed: Notify,
}

#[allow(clippy::expect_used)]
impl CodeModeSessionDelegate for RecordingDelegate {
    fn invoke_tool<'a>(
        &'a self,
        _invocation: CodeModeNestedToolCall,
        _cancellation: CancellationToken,
    ) -> ToolInvocationFuture<'a> {
        // Read on entry as well as after an await, like real delegate implementations.
        self.contexts
            .send(codex_otel::current_span_w3c_trace_context().expect("callback context"))
            .expect("context receiver remains open");
        Box::pin(async move {
            self.release.notified().await;
            self.contexts
                .send(codex_otel::current_span_w3c_trace_context().expect("context after await"))
                .expect("context receiver remains open");
            Ok(serde_json::json!("ready"))
        })
    }

    fn notify<'a>(
        &'a self,
        _call_id: String,
        _cell_id: codex_code_mode::CellId,
        _text: String,
        _cancellation: CancellationToken,
    ) -> NotificationFuture<'a> {
        self.contexts
            .send(codex_otel::current_span_w3c_trace_context().expect("notification context"))
            .expect("context receiver remains open");
        Box::pin(async { Ok(()) })
    }

    fn cell_closed(&self, _cell_id: &codex_code_mode::CellId) {
        self.closed.notify_one();
    }
}
