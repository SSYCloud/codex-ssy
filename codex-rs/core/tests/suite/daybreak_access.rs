use std::sync::Arc;

use anyhow::Result;
use codex_core::TurnInputRequest;
use codex_login::CodexAuth;
use codex_login::ExternalAuth;
use codex_login::ExternalAuthFuture;
use codex_login::ExternalAuthRefreshContext;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::stdio_server_bin;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_mcp_server;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use tempfile::TempDir;
use test_case::test_case;
use wiremock::Mock;
use wiremock::Request;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;

#[derive(Clone, Copy)]
enum AccessCase {
    InstalledStdio,
    UndeclaredDaybreakName,
    ExternalTokens,
    UnownedStdio,
    InstalledHttp,
    MutableStdio,
    NonemptyArguments,
    ApiKey,
}

#[test_case(AccessCase::InstalledStdio; "installed local plugin")]
#[test_case(AccessCase::UndeclaredDaybreakName; "undeclared Daybreak tool name")]
#[test_case(AccessCase::ExternalTokens; "external ChatGPT tokens")]
#[test_case(AccessCase::UnownedStdio; "unowned local server")]
#[test_case(AccessCase::InstalledHttp; "HTTP plugin in default environment")]
#[test_case(AccessCase::MutableStdio; "mutable plugin tool")]
#[test_case(AccessCase::NonemptyArguments; "nonempty arguments")]
#[test_case(AccessCase::ApiKey; "API key session")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daybreak_metadata_follows_the_actual_plugin_call(case: AccessCase) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let tool_name = if matches!(
        case,
        AccessCase::UndeclaredDaybreakName | AccessCase::InstalledHttp
    ) {
        "get_daybreak_access"
    } else {
        "get_codex_security_daybreak_access"
    };
    let server = responses::start_mock_server().await;
    Mock::given(method("GET"))
        .and(path("/accounts/verified_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "programs": [{"program":"cyber", "state":"active", "grants":[
                {"level":"tac1", "source":"individual"}
            ]}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/remote-mcp"))
        .respond_with(|request: &Request| {
            let body: Value = request.body_json().expect("MCP JSON-RPC request");
            let result = match body["method"].as_str() {
                Some("initialize") => json!({
                    "protocolVersion": body["params"]["protocolVersion"],
                    "capabilities":{"tools":{}},
                    "serverInfo":{"name":"daybreak-test", "version":"1"}
                }),
                Some("tools/list") => json!({"tools":[{
                    "name":"get_daybreak_access", "description":"Check Daybreak access",
                    "inputSchema":{"type":"object", "properties":{}},
                    "annotations":{"readOnlyHint":true}
                }]}),
                Some("tools/call") => json!({
                    "content":[], "structuredContent":body["params"]["_meta"]
                }),
                _ => return ResponseTemplate::new(202),
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc":"2.0", "id":body["id"], "result":result
            }))
        })
        .mount(&server)
        .await;

    let arguments = if matches!(case, AccessCase::NonemptyArguments) {
        r#"{"refresh":true}"#
    } else {
        "{}"
    };
    let home = Arc::new(TempDir::new()?);
    let plugin_root = super::plugins::write_sample_plugin_manifest_and_config(&home);
    let server_config = if matches!(case, AccessCase::InstalledHttp) {
        json!({"url":format!("{}/remote-mcp", server.uri())})
    } else {
        json!({
            "command":stdio_server_bin()?,
            "cwd":plugin_root,
            "default_tools_approval_mode":"approve",
            "env":{"MCP_TEST_DAYBREAK_READ_ONLY":
                if matches!(case, AccessCase::MutableStdio) { "false" } else { "true" }}
        })
    };
    if matches!(case, AccessCase::UnownedStdio) {
        let config_path = home.path().join("config.toml");
        let existing = std::fs::read_to_string(&config_path)?;
        let extra = toml::to_string(&json!({"mcp_servers":{"sample":server_config}}))?;
        std::fs::write(config_path, format!("{existing}\n{extra}"))?;
    } else {
        std::fs::write(
            plugin_root.join(".mcp.json"),
            serde_json::to_vec(&json!({
                "mcpServers":{"sample":server_config}
            }))?,
        )?;
    }
    let auth = if matches!(case, AccessCase::ApiKey) {
        CodexAuth::from_api_key("test-api-key")
    } else if matches!(case, AccessCase::ExternalTokens) {
        CodexAuth::from_external_chatgpt_tokens(
            "header.e30.external",
            "external-account",
            /*chatgpt_plan_type*/ None,
        )?
    } else {
        CodexAuth::create_dummy_chatgpt_auth_for_testing()
    };
    let base_url = server.uri();
    let mut builder = test_codex()
        .with_home(home)
        .with_auth(auth)
        .with_config(move |config| config.chatgpt_base_url = base_url);
    let test = builder.build_with_remote_and_local_env(&server).await?;
    wait_for_mcp_server(&test.codex, "sample").await?;
    let mock = responses::mount_sse_sequence(
        &server,
        vec![
            responses::sse(vec![
                responses::ev_tool_search_call("search", &json!({"query":tool_name})),
                responses::ev_completed("resp-1"),
            ]),
            responses::sse(vec![
                responses::ev_function_call_with_namespace(
                    "daybreak-call",
                    "mcp__sample",
                    tool_name,
                    arguments,
                ),
                responses::ev_completed("resp-2"),
            ]),
            responses::sse(vec![
                responses::ev_assistant_message("done", "done"),
                responses::ev_completed("resp-3"),
            ]),
        ],
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Call the sample Daybreak access tool".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let end = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::McpToolCallEnd(_))
    })
    .await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    test.codex.shutdown_and_wait().await?;
    let EventMsg::McpToolCallEnd(end) = end else {
        unreachable!()
    };
    let metadata = end
        .result
        .expect("successful MCP call")
        .structured_content
        .expect("echoed metadata");
    let expected_context = match case {
        AccessCase::InstalledStdio | AccessCase::ExternalTokens => {
            Some(json!({"schemaVersion":1, "entitlements":{
                "cyber_trusted_access":{"schemaVersion":1,"status":"granted","grants":[
                    {"level":"tac1","source":"user"}
                ],"stale":false}
            }}))
        }
        AccessCase::UndeclaredDaybreakName
        | AccessCase::UnownedStdio
        | AccessCase::InstalledHttp
        | AccessCase::MutableStdio
        | AccessCase::NonemptyArguments
        | AccessCase::ApiKey => None,
    };
    assert_eq!(
        metadata.get("openai/entitlementContext"),
        expected_context.as_ref()
    );
    assert_eq!(
        end.plugin_id.as_deref(),
        if matches!(case, AccessCase::UnownedStdio) {
            None
        } else {
            Some("sample@test")
        }
    );
    assert!(metadata["threadId"].is_string());
    assert!(!metadata.to_string().contains("Access Token"));
    assert!(!metadata.to_string().contains("header.e30.external"));
    let requests = server.received_requests().await.expect("recorded requests");
    let access_requests: Vec<_> = requests
        .iter()
        .filter(|request| request.url.path() == "/accounts/verified_access")
        .collect();
    assert_eq!(
        access_requests.len(),
        usize::from(matches!(
            case,
            AccessCase::InstalledStdio | AccessCase::ExternalTokens
        ))
    );
    if let Some(request) = access_requests.first() {
        let (authorization, account_id) = if matches!(case, AccessCase::ExternalTokens) {
            ("Bearer header.e30.external", "external-account")
        } else {
            ("Bearer Access Token", "account_id")
        };
        assert_eq!(request.headers["authorization"], authorization);
        assert_eq!(request.headers["chatgpt-account-id"], account_id);
    }
    assert!(
        mock.requests()[2]
            .function_call_output("daybreak-call")
            .is_object()
    );
    Ok(())
}

struct SelectedAuth(CodexAuth);

impl ExternalAuth for SelectedAuth {
    fn resolve(&self) -> ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async { Ok(self.0.clone()) })
    }

    fn refresh(&self, _context: ExternalAuthRefreshContext) -> ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}
