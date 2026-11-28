//! Exercise incremental tool updates across a persisted old-to-new app-server resume.

use core_test_support::responses;
use serde_json::Value;

fn spawn_agent_declarations(input: &[Value]) -> Vec<&Value> {
    input
        .iter()
        .filter(|item| item["type"] == "additional_tools")
        .filter_map(|item| responses::namespace_child_tool(item, "collaboration", "spawn_agent"))
        .collect()
}
