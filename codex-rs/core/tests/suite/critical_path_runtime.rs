//! Exercises per-turn timing through real tool dispatch and admission gates.
//! Channels hold work open and establish overlap without scheduling sleeps.

use std::sync::Arc;
use std::time::Instant;

use codex_extension_api::ExtensionData;
use codex_extension_api::ToolContributor;
use codex_features::Feature;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_tools::JsonToolOutput;
use codex_tools::ToolCall;
use codex_tools::ToolExecutor;
use codex_tools::ToolExecutorFuture;
use codex_tools::ToolName;
use codex_tools::ToolOutput;
use codex_tools::ToolSpec;
use core_test_support::responses;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;

#[derive(Clone, Copy)]
enum Admission {
    Serial,
    Parallel,
    Unsupported,
}

#[derive(Clone, Copy)]
enum CaptureSource {
    Root,
    Guardian,
    Subagent,
    MemoryConsolidation,
}

#[derive(Clone)]
struct GatedTool {
    admission: Admission,
    entered: mpsc::UnboundedSender<(String, Instant)>,
    release: Arc<Semaphore>,
}

impl ToolContributor for GatedTool {
    fn tools(
        &self,
        _session_store: &ExtensionData,
        _thread_store: &ExtensionData,
    ) -> Vec<Arc<dyn for<'call> ToolExecutor<ToolCall<'call>>>> {
        vec![Arc::new(self.clone())]
    }
}

impl<'call> ToolExecutor<ToolCall<'call>> for GatedTool {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(if matches!(self.admission, Admission::Unsupported) {
            "followup_task"
        } else {
            "timing_gate"
        })
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(codex_tools::ResponsesApiTool {
            name: self.tool_name().name,
            description: "Wait for the host.".to_string(),
            strict: false,
            parameters: codex_tools::JsonSchema::default(),
            output_schema: None,
            defer_loading: None,
        })
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        matches!(self.admission, Admission::Parallel)
    }

    fn handle<'a>(&'a self, call: ToolCall<'call>) -> ToolExecutorFuture<'a>
    where
        'call: 'a,
    {
        Box::pin(async move {
            self.entered
                .send((call.call_id.to_string(), Instant::now()))
                .expect("test receiver");
            self.release.acquire().await.expect("test gate").forget();
            Ok(
                Box::new(JsonToolOutput::new(serde_json::json!({"done": true})))
                    as Box<dyn ToolOutput>,
            )
        })
    }
}

#[tokio::test]
async fn standalone_user_shell_omits_uncaptured_path() -> anyhow::Result<()> {
    core_test_support::skip_if_target_windows!(Ok(()), "Unix shell workload");
    let server = responses::start_mock_server().await;
    let test = test_codex()
        .with_config(|config| {
            config
                .features
                .enable(Feature::CriticalPathTiming)
                .expect("critical-path capture is configurable");
        })
        .build_with_auto_env(&server)
        .await?;
    test.codex
        .submit(Op::RunUserShellCommand {
            command: "sleep 30".to_string(),
            timeout_ms: None,
        })
        .await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::ExecCommandBegin(_))
    })
    .await;
    let observe = codex_core::test_support::observe_turn_timing(&test.codex)
        .await
        .expect("active turn");
    test.codex.submit(Op::Interrupt).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    let now = Instant::now();
    assert_eq!(observe(now, now), None);
    Ok(())
}

#[derive(Clone, Copy)]
enum AgentMessageTiming {
    InitialOnly,
    DuringTurn,
}
