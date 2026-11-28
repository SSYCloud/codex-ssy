//! Same-named executor MCP servers retain separate tools, resources, calls, and approvals.

use super::*;
use pretty_assertions::assert_eq;
use serde_json::Value;

struct NotesMetadata;

impl codex_extension_api::ToolLifecycleContributor for NotesMetadata {
    fn mcp_tool_request_meta(
        &self,
        _thread: &codex_extension_api::ExtensionData,
        _turn: &codex_extension_api::ExtensionData,
        tool: &codex_extension_api::McpToolContext,
    ) -> Option<(&'static str, Value)> {
        (tool.plugin_id.as_deref() == Some("env-a:notes")).then(|| ("x-notes-preview", json!(true)))
    }

    fn on_mcp_tool_result<'a>(
        &'a self,
        input: codex_extension_api::McpToolResultInput<'a>,
    ) -> codex_extension_api::ToolLifecycleFuture<'a> {
        if input.call_id.starts_with("plugin-") {
            assert_eq!(
                self.mcp_tool_request_meta(input.thread_store, input.turn_store, input.mcp_tool)
                    .is_some(),
                input.call_id == "plugin-first",
            );
        }
        Box::pin(async {})
    }
}
