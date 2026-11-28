use super::*;
use crate::McpPluginAttribution;
use crate::McpServerKey;
use crate::McpServerPermissions;
use crate::McpServerRegistration;
use crate::server::McpCredentialPolicy;
use codex_config::Constrained;
use codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID;
use codex_config::types::AppToolApproval;
use codex_config::types::AuthKeyringBackendKind;
use codex_plugin::AppConnectorId;
use codex_plugin::PluginCapabilitySummary;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::GranularApprovalConfig;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) fn test_mcp_config(codex_home: PathBuf) -> McpConfig {
    McpConfig {
        client: super::McpClientConfig {
            chatgpt_base_url: "https://chatgpt.com".to_string(),
            requires_read_only_mcp_tools: false,
            protocol_mode: McpProtocolMode::Legacy,
            discover_local_stdio: false,
            mcp_tool_list_changed: true,
            client_elicitation_capability: ElicitationCapability::default(),
        },
        apps_mcp_product_sku: None,
        codex_home,
        mcp_enterprise_managed_auth: None,
        ema_state: Default::default(),
        mcp_ema_cancellation: codex_config::McpEmaCancellation::default(),
        xaa_enabled: false,
        mcp_oauth_credentials_store_mode: OAuthCredentialsStoreMode::default(),
        oauth_refresh_mode: McpOAuthRefreshMode::Legacy,
        auth_keyring_backend_kind: AuthKeyringBackendKind::default(),
        mcp_oauth_callback_port: None,
        mcp_oauth_callback_url: None,
        optional_mcp_startup_grace: DEFAULT_OPTIONAL_MCP_STARTUP_GRACE,
        skill_mcp_dependency_install_enabled: true,
        approval_policy: Constrained::allow_any(AskForApproval::OnRequest),
        permission_profile: PermissionProfile::default(),
        host_cwd: AbsolutePathBuf::current_dir().expect("test working directory"),
        config_layer_stack: codex_config::ConfigLayerStack::default(),
        plugins: Default::default(),
        approvals_reviewer: codex_config::types::ApprovalsReviewer::default(),
        environment_cwds: HashMap::new(),
        environment_use_mxc: HashMap::new(),
        server_permissions: HashMap::new(),
        codex_self_exe: None,
        codex_linux_sandbox_exe: None,
        use_legacy_landlock: false,
        apps_enabled: false,
        apps_early_resource_discovery: false,
        prefix_mcp_tool_names: true,
        non_prefixed_mcp_tool_servers: Vec::new(),
        host_owned_apps_protocol_mode: McpProtocolMode::Legacy,
        mcp_server_catalog: ResolvedMcpCatalog::default(),
        connector_snapshot: codex_connectors::ConnectorSnapshot::default(),
        executor_discovery_v2: None,
    }
}

pub(crate) fn test_elicitation_config(
    server_name: &str,
    approval_policy: AskForApproval,
    permission_profile: PermissionProfile,
) -> Arc<McpConfig> {
    let mut config = test_mcp_config(PathBuf::new());
    config.approval_policy = Constrained::allow_any(approval_policy);
    config.permission_profile = permission_profile;
    config.server_permissions.insert(
        McpServerKey::unscoped(server_name),
        McpServerPermissions::Thread,
    );
    Arc::new(config)
}

#[test]
fn qualified_mcp_tool_name_prefix_sanitizes_server_names_without_lowercasing() {
    assert_eq!(
        qualified_mcp_tool_name_prefix("Some-Server"),
        "mcp__Some_Server__".to_string()
    );
}

#[test]
fn mcp_server_permissions_handle_unattached_and_threadless_servers() {
    let mut config = test_mcp_config(PathBuf::new());
    config.permission_profile = PermissionProfile::Disabled;
    let mut missing_server = codex_apps_mcp_server_config(
        "https://example.com",
        /*apps_mcp_product_sku*/ None,
        /*originator*/ None,
    );
    missing_server.environment_id = "missing".to_string();
    let mut selected_server = missing_server.clone();
    selected_server.environment_id = "unattached".to_string();
    let mut catalog = ResolvedMcpCatalog::builder();
    catalog.register(McpServerRegistration::from_config(
        "missing".to_string(),
        missing_server,
    ));
    catalog.register(McpServerRegistration::from_selected_plugin(
        "selected".to_string(),
        McpPluginAttribution::new("selected@test".to_string(), "Selected".to_string()),
        /*selection_order*/ 0,
        codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID,
        selected_server,
    ));
    config.mcp_server_catalog = catalog.build();
    let servers = effective_mcp_servers(&config, /*auth*/ None);
    let selected_key = McpServerKey::in_environment("unattached", "selected");
    assert_eq!(config.permission_profile_for_server(&selected_key), None);
    config.set_server_permissions(&servers, std::iter::empty());

    assert_eq!(
        config.permission_profile_for_server(&selected_key),
        Some(&PermissionProfile::Disabled)
    );
    assert_eq!(
        config.permission_profile_for_server(&McpServerKey::unscoped("missing")),
        None
    );

    let config = config.for_threadless_operations(&servers);
    assert_eq!(
        config.permission_profile_for_server(&selected_key),
        Some(&PermissionProfile::default())
    );
}

#[test]
fn mcp_prompt_auto_approval_honors_unrestricted_managed_profiles() {
    assert!(mcp_permission_prompt_is_auto_approved(
        AskForApproval::Never,
        &PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions::Unrestricted,
            network: NetworkSandboxPolicy::Enabled,
        },
        McpPermissionPromptAutoApproveContext::default(),
    ));
    assert!(mcp_permission_prompt_is_auto_approved(
        AskForApproval::Never,
        &PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions::Unrestricted,
            network: NetworkSandboxPolicy::Restricted,
        },
        McpPermissionPromptAutoApproveContext::default(),
    ));
    assert!(!mcp_permission_prompt_is_auto_approved(
        AskForApproval::Never,
        &PermissionProfile::read_only(),
        McpPermissionPromptAutoApproveContext::default(),
    ));
    assert!(!mcp_permission_prompt_is_auto_approved(
        AskForApproval::OnRequest,
        &PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions::Unrestricted,
            network: NetworkSandboxPolicy::Enabled,
        },
        McpPermissionPromptAutoApproveContext::default(),
    ));
}

#[test]
fn mcp_prompt_auto_approval_honors_approved_tools_in_all_permission_modes() {
    for approval_policy in [
        AskForApproval::UnlessTrusted,
        AskForApproval::OnRequest,
        AskForApproval::Granular(GranularApprovalConfig {
            sandbox_approval: true,
            rules: true,
            skill_approval: true,
            request_permissions: true,
            mcp_elicitations: true,
        }),
        AskForApproval::Never,
    ] {
        assert!(mcp_permission_prompt_is_auto_approved(
            approval_policy,
            &PermissionProfile::read_only(),
            McpPermissionPromptAutoApproveContext {
                tool_approval_mode: Some(AppToolApproval::Approve),
            },
        ));
    }

    assert!(!mcp_permission_prompt_is_auto_approved(
        AskForApproval::OnRequest,
        &PermissionProfile::read_only(),
        McpPermissionPromptAutoApproveContext {
            tool_approval_mode: Some(AppToolApproval::Auto),
        },
    ));
}

#[test]
fn tool_plugin_context_collects_app_and_mcp_sources() {
    let alpha_key = McpServerKey::in_environment(DEFAULT_MCP_SERVER_ENVIRONMENT_ID, "alpha");
    let mut config = test_mcp_config(PathBuf::new());
    let mut catalog = ResolvedMcpCatalog::builder();
    catalog.register(McpServerRegistration::from_plugin(
        "alpha".to_string(),
        McpPluginAttribution::new("alpha@test".to_string(), "alpha-plugin".to_string()),
        /*plugin_order*/ 0,
        codex_apps_mcp_server_config(
            "https://alpha.example",
            /*apps_mcp_product_sku*/ None,
            /*originator*/ None,
        ),
    ));
    config.mcp_server_catalog = catalog.build();
    config.connector_snapshot =
        codex_connectors::ConnectorSnapshot::from_plugin_capability_summaries(&[
            PluginCapabilitySummary {
                config_name: "alpha@test".to_string(),
                display_name: "alpha-plugin".to_string(),
                plugin_namespace: None,
                app_connector_ids: vec![AppConnectorId("connector_example".to_string())],
                mcp_server_names: vec!["alpha".to_string()],
                ..PluginCapabilitySummary::default()
            },
            PluginCapabilitySummary {
                config_name: "beta@test".to_string(),
                display_name: "beta-plugin".to_string(),
                plugin_namespace: None,
                app_connector_ids: vec![
                    AppConnectorId("connector_example".to_string()),
                    AppConnectorId("connector_gmail".to_string()),
                ],
                mcp_server_names: vec!["beta".to_string()],
                ..PluginCapabilitySummary::default()
            },
        ]);
    let provenance = tool_plugin_context(&config);

    assert_eq!(
        provenance,
        ToolPluginContext {
            disabled_connector_ids: HashSet::new(),
            plugin_display_names_by_connector_id: HashMap::from([
                (
                    "connector_example".to_string(),
                    vec!["alpha-plugin".to_string(), "beta-plugin".to_string()],
                ),
                (
                    "connector_gmail".to_string(),
                    vec!["beta-plugin".to_string()],
                ),
            ]),
            plugin_display_names_by_server: HashMap::from([(
                alpha_key.clone(),
                vec!["alpha-plugin".to_string()],
            )]),
            plugin_ids_by_server: HashMap::from([(alpha_key.clone(), "alpha@test".to_string(),)]),
            selected_plugin_server_keys: HashSet::new(),
        }
    );
    assert_eq!(
        provenance.plugin_id_for_server(&alpha_key),
        Some("alpha@test")
    );
    assert_eq!(
        provenance.plugin_id_for_server(&McpServerKey::unscoped("beta")),
        None
    );
}

#[test]
fn selected_plugin_attribution_does_not_join_an_unrelated_local_summary() {
    let key = McpServerKey::in_environment(DEFAULT_MCP_SERVER_ENVIRONMENT_ID, "github");
    let mut config = test_mcp_config(PathBuf::new());
    let mut catalog = ResolvedMcpCatalog::builder();
    catalog.register(McpServerRegistration::from_selected_plugin(
        "github".to_string(),
        McpPluginAttribution::new(
            "shared-plugin-id".to_string(),
            "Executor GitHub".to_string(),
        ),
        /*selection_order*/ 0,
        "executor-1",
        codex_apps_mcp_server_config(
            "https://github.example",
            /*apps_mcp_product_sku*/ None,
            /*originator*/ None,
        ),
    ));
    config.mcp_server_catalog = catalog.build();
    config.connector_snapshot =
        codex_connectors::ConnectorSnapshot::from_plugin_capability_summaries(&[
            PluginCapabilitySummary {
                config_name: "shared-plugin-id".to_string(),
                display_name: "Local GitHub".to_string(),
                plugin_namespace: None,
                mcp_server_names: vec!["github".to_string()],
                ..PluginCapabilitySummary::default()
            },
        ]);

    let provenance = tool_plugin_context(&config);

    assert_eq!(
        provenance,
        ToolPluginContext {
            disabled_connector_ids: HashSet::new(),
            plugin_display_names_by_connector_id: HashMap::new(),
            plugin_display_names_by_server: HashMap::from([(
                key.clone(),
                vec!["Executor GitHub".to_string()],
            )]),
            plugin_ids_by_server: HashMap::from([(key.clone(), "shared-plugin-id".to_string(),)]),
            selected_plugin_server_keys: HashSet::from([key.clone()]),
        }
    );
    assert!(provenance.is_selected_plugin_server(&key));
}

#[test]
fn codex_apps_mcp_url_for_base_url_uses_plugin_service_paths() {
    assert_eq!(
        codex_apps_mcp_url_for_base_url("https://chatgpt.com/backend-api"),
        "https://chatgpt.com/backend-api/ps/mcp"
    );
    assert_eq!(
        codex_apps_mcp_url_for_base_url("https://chat.openai.com"),
        "https://chat.openai.com/backend-api/ps/mcp"
    );
    assert_eq!(
        codex_apps_mcp_url_for_base_url("https://gov.chatgpt.com/backend-api/"),
        "https://gov.chatgpt.com/backend-api/ps/mcp"
    );
    assert_eq!(
        codex_apps_mcp_url_for_base_url("http://localhost:8080/api/codex"),
        "http://localhost:8080/api/codex/ps/mcp"
    );
    assert_eq!(
        codex_apps_mcp_url_for_base_url("http://localhost:8080"),
        "http://localhost:8080/api/codex/ps/mcp"
    );
}

#[test]
fn codex_apps_server_config_forwards_thread_originator_header() {
    let config = codex_apps_mcp_server_config(
        "https://chatgpt.com",
        /*apps_mcp_product_sku*/ None,
        Some("thread_originator"),
    );

    match &config.transport {
        McpServerTransportConfig::StreamableHttp {
            http_headers,
            env_http_headers,
            ..
        } => {
            assert_eq!(
                http_headers,
                &Some(HashMap::from([
                    ("originator".to_string(), "thread_originator".to_string()),
                    ("X-OpenAI-Product-Sku".to_string(), "codex".to_string()),
                ]))
            );
            assert!(env_http_headers.is_none());
        }
        other => panic!("expected streamable http transport, got {other:?}"),
    }
}

#[test]
fn codex_apps_server_config_sets_product_sku_header() {
    for (configured_product_sku, expected_product_sku) in [(None, "codex"), (Some("tpp"), "tpp")] {
        let config = codex_apps_mcp_server_config(
            "https://chatgpt.com",
            configured_product_sku,
            /*originator*/ None,
        );

        match &config.transport {
            McpServerTransportConfig::StreamableHttp {
                http_headers,
                env_http_headers,
                ..
            } => {
                assert_eq!(
                    http_headers,
                    &Some(HashMap::from([(
                        "X-OpenAI-Product-Sku".to_string(),
                        expected_product_sku.to_string(),
                    )]))
                );
                assert!(env_http_headers.is_none());
            }
            other => panic!("expected streamable http transport, got {other:?}"),
        }
    }
}

#[test]
fn effective_mcp_servers_preserve_executor_credential_policy() {
    let mut config = test_mcp_config(PathBuf::new());
    let server: McpServerConfig = serde_json::from_value(serde_json::json!({
        "url": "https://executor.example/mcp",
        "environment_id": "remote",
        "bearer_token_env_var": "MCP_EXECUTOR_CREDENTIAL_CANARY",
    }))
    .expect("valid MCP server config");
    let mut catalog = ResolvedMcpCatalog::builder();
    catalog.register(McpServerRegistration::from_executor_config(
        "executor".to_string(),
        server.clone(),
    ));
    catalog.register(McpServerRegistration::from_config(
        "host".to_string(),
        server,
    ));
    config.mcp_server_catalog = catalog.build();
    let effective = effective_mcp_servers(&config, /*auth*/ None);

    assert_eq!(
        effective[&McpServerKey::in_environment("remote", "executor")].credential_policy(),
        McpCredentialPolicy::ExecutorOnly,
    );
    assert_eq!(
        effective[&McpServerKey::unscoped("host")].credential_policy(),
        McpCredentialPolicy::HostFallbackAllowed,
    );
}

#[test]
fn effective_mcp_servers_preserve_chatgpt_auth_for_trusted_origins() {
    for (base_url, server_url) in [
        ("https://chatgpt-staging.com", "https://chatgpt-staging.com"),
        (
            "https://preview.chatgpt-staging.com",
            "https://preview.chatgpt-staging.com",
        ),
        ("https://gov.chatgpt.com", "https://chatgpt.com"),
        (
            "https://chatgpt.com",
            "https://gov.chatgpt.com/backend-api/",
        ),
        ("https://chatgpt.com", "https://GOV.CHATGPT.COM:443"),
    ] {
        let mut config = test_mcp_config(PathBuf::new());
        config.client.chatgpt_base_url = base_url.to_string();
        let server = codex_apps_mcp_server_config(
            server_url, /*apps_mcp_product_sku*/ None, /*originator*/ None,
        );
        let mut catalog = ResolvedMcpCatalog::builder();
        catalog.register(McpServerRegistration::from_config(
            "trusted".to_string(),
            server,
        ));
        config.mcp_server_catalog = catalog.build();

        let effective = effective_mcp_servers(&config, /*auth*/ None);

        assert_eq!(
            effective[&McpServerKey::unscoped("trusted")].config().auth,
            McpServerAuth::ChatGpt,
            "backend {base_url}, server {server_url}",
        );
    }
}

#[test]
fn effective_mcp_servers_reject_untrusted_origins_for_chatgpt_auth() {
    for url in [
        "http://gov.chatgpt.com",
        "https://gov.chatgpt.com:8443",
        "https://gov.chatgpt.com.evil.example",
        "https://sub.gov.chatgpt.com",
        "https://gov.chatgpt.com.",
        "https://gov.chatgpt.com@evil.example",
        "https://example.com",
    ] {
        let mut config = test_mcp_config(PathBuf::new());
        config.client.chatgpt_base_url = url.to_string();
        let server = codex_apps_mcp_server_config(
            url, /*apps_mcp_product_sku*/ None, /*originator*/ None,
        );
        let mut catalog = ResolvedMcpCatalog::builder();
        catalog.register(McpServerRegistration::from_config(
            "untrusted".to_string(),
            server,
        ));
        config.mcp_server_catalog = catalog.build();

        let effective = effective_mcp_servers(&config, /*auth*/ None);

        assert_eq!(
            effective[&McpServerKey::unscoped("untrusted")]
                .config()
                .auth,
            McpServerAuth::OAuth,
            "server {url}",
        );
    }
}
