//! Checks prefix normalization and rendering without exercising tool execution.

use super::*;
use codex_code_mode::CodeModeToolKind;
use codex_protocol::openai_models::IndirectDescriptionPrefixes;
use pretty_assertions::assert_eq;

#[test]
fn flat_tool_descriptions_use_trimmed_namespace_prefixes() {
    let configured = IndirectDescriptionPrefixes {
        namespaces: Some(BTreeMap::from([(
            "functions".to_string(),
            " \nFunction guidance.\t ".to_string(),
        )])),
        ..Default::default()
    };
    let original = ToolDefinition {
        name: "inspect".to_string(),
        tool_name: ToolName::plain("inspect"),
        description: "Inspect.".to_string(),
        kind: CodeModeToolKind::Function,
        input_schema: None,
        input_schema_max_bytes: None,
        output_schema: None,
    };
    let mut tools = [original.clone()];
    IndirectNamespacePrefixes::new(Some(&configured), [], [])
        .unwrap()
        .apply_code_mode(&mut tools);
    assert_eq!(
        tools,
        [ToolDefinition {
            description: "Function guidance.\n\nInspect.".to_string(),
            ..original
        }]
    );
}

#[test]
fn matching_prefixes_cover_each_namespace_once() {
    let servers = BTreeMap::from([
        ("codex_apps".to_string(), " App guidance. ".to_string()),
        ("apps_alias".to_string(), "App guidance.\n".to_string()),
    ]);
    let exact = BTreeMap::from([(
        "mcp__codex_apps__gmail".to_string(),
        "App guidance.".to_string(),
    )]);
    let configured = IndirectDescriptionPrefixes {
        namespaces: Some(exact),
        mcp_servers: Some(servers),
        ..Default::default()
    };
    let original = ["gmail", "calendar", "drive", "slack"].map(|app| ToolDefinition {
        name: format!("mcp__codex_apps__{app}__search"),
        tool_name: ToolName::namespaced(format!("mcp__codex_apps__{app}"), "search"),
        description: "Search.".to_string(),
        kind: CodeModeToolKind::Function,
        input_schema: None,
        input_schema_max_bytes: None,
        output_schema: None,
    });
    let mut tools = original.clone();
    let namespaces = original
        .iter()
        .map(|tool| ("codex_apps", tool.tool_name.namespace.as_deref().unwrap()))
        .chain([
            ("codex_apps", "mcp__codex_apps__gmail"),
            ("apps_alias", "mcp__codex_apps__gmail"),
        ]);
    IndirectNamespacePrefixes::new(Some(&configured), namespaces, [])
        .unwrap()
        .apply_code_mode(&mut tools);
    let expected = original
        .into_iter()
        .map(|tool| ToolDefinition {
            description: "App guidance.\n\nSearch.".to_string(),
            ..tool
        })
        .collect::<Vec<_>>();
    assert_eq!(tools.as_slice(), expected);
}

#[test]
fn conflicting_namespace_and_server_prefixes_report_keys_without_values() {
    for (namespace_prefix, server_prefix) in [
        ("Namespace guidance.", "Server guidance."),
        ("", "Server guidance."),
        ("Namespace guidance.", " \n"),
    ] {
        let configured = IndirectDescriptionPrefixes {
            namespaces: Some(BTreeMap::from([(
                "mcp__reports_one".to_string(),
                namespace_prefix.to_string(),
            )])),
            mcp_servers: Some(BTreeMap::from([(
                "reports.one".to_string(),
                server_prefix.to_string(),
            )])),
            ..Default::default()
        };
        let error = IndirectNamespacePrefixes::new(
            Some(&configured),
            [("reports.one", "mcp__reports_one")],
            [],
        )
        .err()
        .expect("conflicting prefixes")
        .to_string();
        assert_eq!(
            error,
            "Conflicting indirect description prefixes for namespace `mcp__reports_one`: `namespaces.mcp__reports_one` and `mcp_servers.reports.one`",
        );
    }
}

#[test]
fn conflicting_mcp_servers_report_the_shared_namespace() {
    let configured = IndirectDescriptionPrefixes {
        mcp_servers: Some(BTreeMap::from([
            ("reports.one".to_string(), "First guidance.".to_string()),
            ("reports.two".to_string(), "Second guidance.".to_string()),
        ])),
        ..Default::default()
    };
    let error = IndirectNamespacePrefixes::new(
        Some(&configured),
        [("reports.one", "shared"), ("reports.two", "shared")],
        [],
    )
    .err()
    .expect("conflicting prefixes")
    .to_string();
    assert_eq!(
        error,
        "Conflicting indirect description prefixes for namespace `shared`: `mcp_servers.reports.one` and `mcp_servers.reports.two`",
    );
}
