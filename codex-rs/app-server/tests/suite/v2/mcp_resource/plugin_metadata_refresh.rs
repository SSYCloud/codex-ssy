//! Exercises installed-metadata refreshes against live MCP and bundled plugin skills.

use super::*;
use codex_app_server_protocol::PluginInstalledResponse;
use codex_app_server_protocol::PluginReconcileResponse;
use codex_app_server_protocol::SkillMetadata;
use codex_app_server_protocol::SkillsListParams;
use codex_app_server_protocol::SkillsListResponse;
use pretty_assertions::assert_eq;

fn write_fixture_mcp(root: &std::path::Path, name: &str) -> Result<()> {
    std::fs::write(
        root.join(".mcp.json"),
        serde_json::to_vec(&json!({
            "mcpServers": {(name): {"type": "http", "url": "http://127.0.0.1:9/mcp"}}
        }))?,
    )?;
    Ok(())
}

async fn reconcile_plugins(app_server: &mut TestAppServer) -> Result<PluginReconcileResponse> {
    let request = app_server
        .send_raw_request("plugin/reconcile", Some(json!({})))
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request)).await?
}

async fn expect_fixture_mcp(
    app_server: &mut TestAppServer,
    thread_id: &str,
    expected: &str,
) -> Result<()> {
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let request = app_server
                .send_raw_request("mcpServerStatus/list", Some(json!({"threadId": thread_id})))
                .await?;
            let response: serde_json::Value = app_server.read_response(request).await?;
            let names = response["data"]
                .as_array()
                .context("missing MCP status data")?
                .iter()
                .filter_map(|row| row["name"].as_str())
                .filter(|name| name.starts_with("fixture-"))
                .collect::<Vec<_>>();
            if names == [expected] {
                return Ok::<(), anyhow::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await??;
    Ok(())
}

async fn refresh_and_expect_logo(app_server: &mut TestAppServer, logo: &str) -> Result<()> {
    // plugin/installed starts the real background sync with the production callback.
    // Reconcile acquires the same gate, so its completion fences the background pass.
    let request = app_server
        .send_raw_request("plugin/installed", Some(json!({})))
        .await?;
    let _: PluginInstalledResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request)).await??;
    let request = app_server
        .send_raw_request("plugin/reconcile", Some(json!({})))
        .await?;
    let reconciled: PluginReconcileResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request)).await??;
    assert!(reconciled.failed_remote_plugin_ids.is_empty());
    assert!(
        reconciled
            .failed_materialization_remote_plugin_ids
            .is_empty()
    );
    let request = app_server
        .send_raw_request("plugin/installed", Some(json!({})))
        .await?;
    let installed: PluginInstalledResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request)).await??;
    let plugin = installed
        .marketplaces
        .iter()
        .flat_map(|marketplace| &marketplace.plugins)
        .find(|plugin| plugin.name == "demo-plugin")
        .context("installed plugin should be exposed through the public API")?;
    assert_eq!(
        plugin
            .interface
            .as_ref()
            .and_then(|info| info.logo_url.as_deref()),
        Some(logo)
    );
    // Finish the follow-up read's background pass before changing the next snapshot.
    let request = app_server
        .send_raw_request("plugin/reconcile", Some(json!({})))
        .await?;
    let _: PluginReconcileResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request)).await??;
    Ok(())
}

async fn list_plugin_skills(
    app_server: &mut TestAppServer,
    cwd: &Path,
) -> Result<Vec<SkillMetadata>> {
    let request = app_server
        .send_skills_list_request(SkillsListParams {
            cwds: vec![cwd.to_path_buf()],
            force_reload: false,
        })
        .await?;
    let response: SkillsListResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request)).await??;
    assert_eq!(response.data.len(), 1);
    assert!(response.data[0].errors.is_empty());
    Ok(response
        .data
        .into_iter()
        .flat_map(|entry| entry.skills)
        .filter(|skill| skill.plugin_id.as_deref() == Some("demo-plugin@openai-curated-remote"))
        .collect())
}

async fn read_mcp_skill_resource(app_server: &mut TestAppServer, thread_id: &str) -> Result<()> {
    let request = app_server
        .send_mcp_resource_read_request(McpResourceReadParams {
            environment_id: None,
            meta: None,
            thread_id: Some(thread_id.to_string()),
            origin_call_id: None,
            server: "codex_apps".to_string(),
            uri: SKILL_MAIN_PROMPT_URI.to_string(),
            connector_id: None,
            target: None,
        })
        .await?;
    let response: McpResourceReadResponse =
        timeout(DEFAULT_READ_TIMEOUT, app_server.read_response(request)).await??;
    assert_eq!(
        response,
        McpResourceReadResponse {
            contents: vec![McpResourceContent::Text {
                uri: SKILL_MAIN_PROMPT_URI.to_string(),
                mime_type: Some("text/markdown".to_string()),
                text: SKILL_CONTENTS.to_string(),
                meta: None,
            }],
            origin_call_id: None,
        }
    );
    Ok(())
}
