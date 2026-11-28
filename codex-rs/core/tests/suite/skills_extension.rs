use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Result;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigRequirements;
use codex_config::ConfigRequirementsToml;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_core::config::Config;
use codex_core::config::Constrained;
use codex_exec_server::CreateDirectoryOptions;
use codex_exec_server::ExecParams;
use codex_exec_server::ExecProcessEvent;
use codex_exec_server::ProcessId;
use codex_extension_api::ExtensionDataInit;
use codex_extension_api::ExtensionEventSink;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_extension_api::ExtensionWarning;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_mcp::CODEX_APPS_MCP_SERVER_NAME;
use codex_models_manager::bundled_models_response;
use codex_otel::OtelExporter;
use codex_otel::OtelHttpProtocol;
use codex_otel::OtelProvider;
use codex_otel::OtelSettings;
use codex_otel::THREAD_SKILLS_KEPT_TOTAL_METRIC;
use codex_protocol::capabilities::CapabilityRootLocation;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::TruncationPolicyConfig;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::protocol::TurnSettingsUpdate;
use codex_protocol::protocol::TurnSettingsUpdateOutcome;
use codex_protocol::request_permissions::PermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::user_input::UserInput;
use codex_skills_extension::ExecutorSkillProvider;
use codex_skills_extension::HostSkillProvider;
use codex_skills_extension::SkillProvider;
use codex_skills_extension::SkillProviders;
use codex_skills_extension::SkillsExtensionConfig;
use codex_skills_extension::catalog::SkillAuthority;
use codex_skills_extension::catalog::SkillCatalog;
use codex_skills_extension::catalog::SkillCatalogEntry;
use codex_skills_extension::catalog::SkillPackageId;
use codex_skills_extension::catalog::SkillProviderError;
use codex_skills_extension::catalog::SkillReadResult;
use codex_skills_extension::catalog::SkillResourceId;
use codex_skills_extension::catalog::SkillSearchResult;
use codex_skills_extension::catalog::SkillSourceKind;
use codex_skills_extension::install;
use codex_skills_extension::install_with_providers;
use codex_skills_extension::provider::SkillListQuery;
use codex_skills_extension::provider::SkillProviderFuture;
use codex_skills_extension::provider::SkillReadRequest;
use codex_skills_extension::provider::SkillSearchRequest;
use codex_utils_path_uri::PathUri;
use codex_utils_string::approx_token_count;
use core_test_support::apps_test_server::AppsTestServer;
use core_test_support::responses;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::skip_if_target_windows;
use core_test_support::skip_if_wine_exec;
use core_test_support::test_codex::TestCodexHarness;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::test_env;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use sha1::Digest;
use tempfile::TempDir;
use test_case::test_case;
use tokio::time::Duration;
use tokio::time::Instant;
use toml::toml;
use wiremock::MockServer;

struct StaticSkillProvider {
    catalog: SkillCatalog,
    main_prompt_contents: Option<String>,
}

pub(super) struct CatalogSkillProvider {
    pub(super) catalog: SkillCatalog,
}

struct PausedCatalogSkillProvider {
    inner: CatalogSkillProvider,
    first_discovery: AtomicBool,
    started: tokio::sync::mpsc::UnboundedSender<String>,
    resume: tokio::sync::Semaphore,
}

impl SkillProvider for PausedCatalogSkillProvider {
    fn list<'a>(&'a self, query: SkillListQuery<'a>) -> SkillProviderFuture<'a, SkillCatalog> {
        Box::pin(async move {
            if query.host_snapshot.is_none() {
                return Ok(SkillCatalog::default());
            }
            if self.first_discovery.swap(/*val*/ false, Ordering::SeqCst) {
                self.started
                    .send(query.turn_id.clone().expect("turn discovery"))
                    .expect("discovery receiver");
                self.resume
                    .acquire()
                    .await
                    .expect("resume discovery")
                    .forget();
            }
            self.inner.list(query).await
        })
    }

    fn read<'a>(
        &'a self,
        request: SkillReadRequest<'a>,
    ) -> SkillProviderFuture<'a, SkillReadResult> {
        self.inner.read(request)
    }

    fn search(&self, request: SkillSearchRequest) -> SkillProviderFuture<'_, SkillSearchResult> {
        self.inner.search(request)
    }
}

#[derive(Debug)]
enum CapturedExtensionEvent {
    Event(Box<Event>),
    Warning(ExtensionWarning),
}

impl CapturedExtensionEvent {
    fn into_warning(self) -> ExtensionWarning {
        match self {
            Self::Warning(warning) => warning,
            Self::Event(event) => panic!("expected extension warning, got {event:?}"),
        }
    }
}

struct ChannelEventSink(std::sync::mpsc::Sender<CapturedExtensionEvent>);

impl ExtensionEventSink for ChannelEventSink {
    fn emit(&self, event: Event) {
        let _ = self.0.send(CapturedExtensionEvent::Event(Box::new(event)));
    }

    fn emit_warning(&self, warning: ExtensionWarning) {
        let _ = self.0.send(CapturedExtensionEvent::Warning(warning));
    }
}

impl SkillProvider for StaticSkillProvider {
    fn list<'a>(&'a self, query: SkillListQuery<'a>) -> SkillProviderFuture<'a, SkillCatalog> {
        // Keep thread context empty so the catalog is exercised through the
        // production turn-input path, where the host snapshot is available.
        let catalog = if query.host_snapshot.is_some() {
            self.catalog.clone()
        } else {
            SkillCatalog::default()
        };
        Box::pin(async move { Ok(catalog) })
    }

    fn read<'a>(
        &'a self,
        request: SkillReadRequest<'a>,
    ) -> SkillProviderFuture<'a, SkillReadResult> {
        let result = self
            .main_prompt_contents
            .clone()
            .map(|contents| SkillReadResult {
                resource: request.resource,
                contents,
            })
            .ok_or_else(|| {
                SkillProviderError::new("production-flow catalog test does not read skills")
            });
        Box::pin(async move { result })
    }

    fn search(&self, _request: SkillSearchRequest) -> SkillProviderFuture<'_, SkillSearchResult> {
        Box::pin(async { Ok(SkillSearchResult::default()) })
    }
}

impl SkillProvider for CatalogSkillProvider {
    fn list<'a>(&'a self, _query: SkillListQuery<'a>) -> SkillProviderFuture<'a, SkillCatalog> {
        Box::pin(async { Ok(self.catalog.clone()) })
    }

    fn read<'a>(
        &'a self,
        _request: SkillReadRequest<'a>,
    ) -> SkillProviderFuture<'a, SkillReadResult> {
        Box::pin(async {
            Err(SkillProviderError::new(
                "production-flow catalog test does not read skills",
            ))
        })
    }

    fn search(&self, _request: SkillSearchRequest) -> SkillProviderFuture<'_, SkillSearchResult> {
        Box::pin(async { Ok(SkillSearchResult::default()) })
    }
}

const FULL_CATALOG_CONTEXT_WINDOW: i64 = 40_000;
const SHORTENING_CONTEXT_WINDOW: i64 = 12_000;
const EXECUTOR_OMITTING_CONTEXT_WINDOW: i64 = 2_000;
const HOST_OMITTING_CONTEXT_WINDOW: i64 = 2_000;
const MIXED_EXECUTOR_OMITTING_CONTEXT_WINDOW: i64 = 2_000;
const MIXED_HOST_OMITTING_CONTEXT_WINDOW: i64 = 6_000;
const HOST_CATALOG: [(&str, &str); 4] = [
    (
        "host-alpha",
        "Host alpha reads local build files, checks repository conventions, and explains the safest small change before editing. It keeps host-only paths visible so the model can choose the right local instructions.",
    ),
    (
        "host-beta",
        "Host beta reviews local test output, follows project-specific validation rules, and reports the smallest useful verification step. It is deliberately detailed enough to exercise description shortening.",
    ),
    (
        "host-delta",
        "Host delta checks local dependency and formatting conventions before a change is finalized. It exists to make the host catalog explicit and to prove later host entries remain visible under pressure.",
    ),
    (
        "host-gamma",
        "Host gamma inspects local configuration layers, keeps repository defaults intact, and points the model at the narrowest relevant file. Its description is long enough to share pressure with every other skill.",
    ),
];
const EXECUTOR_CATALOG: [(&str, &str); 6] = [
    (
        "exec-alpha",
        "Executor alpha inspects environment-owned resources, resolves their exact package identifiers, and reads only the relevant instructions. It demonstrates the executor catalog rendering path under pressure.",
    ),
    (
        "exec-beta",
        "Executor beta searches selected environment capabilities, keeps resource access bounded, and explains which remote instructions are available. It is intentionally long enough to be shortened fairly.",
    ),
    (
        "exec-gamma",
        "Executor gamma reads environment-owned build metadata, preserves authority-aware locators, and avoids inventing filesystem paths. It makes the executor catalog large enough for shared allocation to matter.",
    ),
    (
        "exec-delta",
        "Executor delta follows the selected environment workflow, loads only relevant resources, and reports remote constraints clearly. Its text should remain a visible prefix when descriptions are shortened.",
    ),
    (
        "exec-epsilon",
        "Executor epsilon handles environment-specific validation steps, keeps reads bounded, and leaves unrelated capabilities alone. It proves later executor skills participate in round-robin shortening.",
    ),
    (
        "exec-zeta",
        "Executor zeta resolves the final environment resource carefully, keeps package identifiers exact, and documents what remains available. It is the last explicit executor entry in this fixture.",
    ),
];

fn executor_catalog(skills: &[(&str, &str)]) -> SkillCatalog {
    SkillCatalog {
        is_partial: false,
        entries: skills
            .iter()
            .map(|(name, description)| {
                SkillCatalogEntry::new(
                    SkillPackageId(format!("test/{name}")),
                    SkillAuthority::new(SkillSourceKind::Executor, "test"),
                    *name,
                    *description,
                    SkillResourceId::new(format!("{name}/SKILL.md")),
                )
                .with_display_path(format!("skill://test/{name}/SKILL.md"))
            })
            .collect(),
        warnings: Vec::new(),
    }
}

fn write_host_skills(codex_home: &std::path::Path, skills: &[(&str, &str)]) -> Result<()> {
    for (name, description) in skills {
        let skill_dir = codex_home.join("skills").join(name);
        std::fs::create_dir_all(&skill_dir)?;
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\n# body\n"),
        )?;
    }
    Ok(())
}

fn catalog_extensions(
    executor_catalog: SkillCatalog,
    include_host_provider: bool,
) -> (
    Arc<codex_extension_api::ExtensionRegistry<Config>>,
    std::sync::mpsc::Receiver<CapturedExtensionEvent>,
) {
    let (event_tx, event_rx) = std::sync::mpsc::channel();
    let mut extensions =
        ExtensionRegistryBuilder::<Config>::with_event_sink(Arc::new(ChannelEventSink(event_tx)));
    let mut providers =
        SkillProviders::new().with_executor_provider(Arc::new(CatalogSkillProvider {
            catalog: executor_catalog,
        }));
    if include_host_provider {
        providers = providers.with_host_provider(Arc::new(HostSkillProvider::new()));
    }
    install_with_providers(&mut extensions, providers, |config: &Config| {
        SkillsExtensionConfig {
            include_instructions: config.include_skill_instructions,
            catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
            omit_descriptions: false,
            max_context_tokens: config.skill_max_context_tokens,
            bundled_skills_enabled: false,
            cloud_skill_enabled: false,
            shadow_selection_enabled: false,
        }
    });
    (Arc::new(extensions.build()), event_rx)
}

async fn wait_for_analytics_events(
    server: &MockServer,
    event_type: &str,
    expected_count: usize,
) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let events = responses::received_analytics_events(server, event_type).await;
        if events.len() >= expected_count {
            return events;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {event_type} analytics"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn configure_catalog_test(config: &mut Config) {
    config.include_skill_instructions = true;
    config
        .features
        .enable(Feature::ExecutorCapabilityDiscovery)
        .expect("executor capability discovery should be configurable in tests");
    // A user layer also discovers the real `$HOME/.agents/skills`. Use a temporary system layer so
    // exact catalog and omission assertions only see the skills written under this test's home.
    let system_config_path = config.codex_home.join("config.toml");
    config.config_layer_stack = ConfigLayerStack::new(
        vec![ConfigLayerEntry::new(
            ConfigLayerSource::System {
                file: system_config_path,
            },
            toml! { skills = { bundled = { enabled = false } } }.into(),
        )],
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("skills test config should be valid");
}

fn catalog_text<'a>(developer_texts: &'a [String], name_prefix: &str) -> &'a str {
    developer_texts
        .iter()
        .find(|text| text.contains(&format!("- {name_prefix}-")))
        .map(String::as_str)
        .unwrap_or_else(|| {
            panic!(
                "production request should include {name_prefix} skills, got {developer_texts:?}"
            )
        })
}

fn skill_lines<'a>(catalog_text: &'a str, name_prefix: &str) -> Vec<&'a str> {
    catalog_text
        .lines()
        .filter(|line| line.starts_with(&format!("- {name_prefix}-")))
        .collect()
}

fn skill_names<'a>(skill_lines: &[&'a str]) -> Vec<&'a str> {
    skill_lines
        .iter()
        .map(|line| {
            line.strip_prefix("- ")
                .and_then(|line| line.split_once(": ").map(|(name, _)| name))
                .unwrap_or_else(|| panic!("skill line should contain a name separator: {line}"))
        })
        .collect()
}

fn rendered_description(skill_line: &str) -> &str {
    let (_, after_name) = skill_line
        .split_once(": ")
        .unwrap_or_else(|| panic!("skill line should contain a name separator: {skill_line}"));
    after_name
        .split_once(" (")
        .map_or("", |(description, _)| description)
}

fn assert_full_descriptions(skill_lines: &[&str], expected: &[(&str, &str)]) {
    assert_eq!(
        skill_names(skill_lines),
        expected.iter().map(|(name, _)| *name).collect::<Vec<_>>()
    );
    for (skill_line, (_, expected_description)) in skill_lines.iter().zip(expected) {
        assert_eq!(rendered_description(skill_line), *expected_description);
    }
}

fn assert_shortened_descriptions(skill_lines: &[&str], expected: &[(&str, &str)]) {
    assert_eq!(
        skill_names(skill_lines),
        expected.iter().map(|(name, _)| *name).collect::<Vec<_>>()
    );
    for (skill_line, (_, full_description)) in skill_lines.iter().zip(expected) {
        let description = rendered_description(skill_line);
        assert!(!description.is_empty());
        assert!(full_description.starts_with(description));
        assert!(description.chars().count() < full_description.chars().count());
    }
}

fn metadata_cost(skill_lines: &[&str]) -> usize {
    skill_lines.iter().fold(0usize, |cost, line| {
        cost.saturating_add(approx_token_count(&format!("{line}\n")))
    })
}

fn executor_omission_text(developer_texts: &[String]) -> &str {
    developer_texts
        .iter()
        .find(|text| text.contains("additional skills omitted from this bounded skills list"))
        .map(String::as_str)
        .unwrap_or_else(|| {
            panic!(
                "production request should include the executor omission marker, got {developer_texts:?}"
            )
        })
}

async fn rendered_catalogs(
    host_skills: &[(&str, &str)],
    executor_skills: &[(&str, &str)],
    context_window: i64,
) -> Result<(Vec<String>, Vec<String>)> {
    rendered_catalogs_for_turns(
        host_skills,
        executor_skills,
        context_window,
        /*turn_count*/ 1,
    )
    .await
}

async fn rendered_catalogs_for_turns(
    host_skills: &[(&str, &str)],
    executor_skills: &[(&str, &str)],
    context_window: i64,
    turn_count: usize,
) -> Result<(Vec<String>, Vec<String>)> {
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_sequence(
        &server,
        (0..turn_count)
            .map(|index| {
                let response_id = format!("resp-{index}");
                sse(vec![
                    ev_response_created(&response_id),
                    ev_completed(&response_id),
                ])
            })
            .collect(),
    )
    .await;
    let codex_home = Arc::new(TempDir::new()?);
    if !host_skills.is_empty() {
        write_host_skills(codex_home.path(), host_skills)?;
    }
    let (extensions, event_rx) =
        catalog_extensions(executor_catalog(executor_skills), !host_skills.is_empty());
    let mut builder = test_codex()
        .with_home(Arc::clone(&codex_home))
        .with_extensions(extensions)
        .with_model_info_override("gpt-5.5", move |model_info| {
            model_info.context_window = Some(context_window);
            model_info.max_context_window = None;
        })
        .with_config(configure_catalog_test);
    let test = builder.build_with_auto_env(&server).await?;

    let mut client_warning_messages = Vec::new();
    for _ in 0..turn_count {
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Inspect the available skills.".to_string(),
                text_elements: Vec::new(),
            }]))
            .await?;
        loop {
            match core_test_support::wait_for_event(&test.codex, |_| true).await {
                EventMsg::Warning(warning) => client_warning_messages.push(warning.message),
                EventMsg::TurnComplete(_) => break,
                _ => {}
            }
        }
    }
    let developer_texts = response
        .last_request()
        .expect("production turn should issue a responses request")
        .message_input_texts("developer");
    // Extension warnings are client-visible through the app-server event sink,
    // while core warnings are delivered through the TestCodex event stream.
    // Count both paths so duplicate warning ownership cannot hide in this test.
    client_warning_messages.extend(event_rx.try_iter().filter_map(|event| match event {
        CapturedExtensionEvent::Warning(warning) => Some(warning.message),
        CapturedExtensionEvent::Event(_) => None,
    }));
    let _codex_home_guard = codex_home;
    Ok((developer_texts, client_warning_messages))
}

#[derive(Clone, Copy)]
enum RepositoryReadAccess {
    Full,
    Repository,
    OuterMarkerOnly,
    NoMarkers,
}

#[test_case(RepositoryReadAccess::Full; "full read access")]
#[test_case(RepositoryReadAccess::Repository; "repository-only read access")]
#[test_case(RepositoryReadAccess::OuterMarkerOnly; "inner repository marker hidden")]
#[test_case(RepositoryReadAccess::NoMarkers; "all repository markers hidden")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capability_sections_render_in_order_with_host_repo_and_plugin_skills(
    repository_read_access: RepositoryReadAccess,
) -> Result<()> {
    skip_if_wine_exec!(
        Ok(()),
        "executor-backed repo skills require matching host and executor path conventions"
    );
    skip_if_no_network!(Ok(()));
    if !matches!(repository_read_access, RepositoryReadAccess::Full) {
        skip_if_target_windows!(
            Ok(()),
            "restricted reads require the elevated Windows sandbox backend"
        );
    }

    const HOST_SKILL_BODY: &str = "Use the host skill instructions.";
    const REPO_SKILL_BODY: &str = "Use the repository skill instructions.";
    const PLUGIN_SKILL_BODY: &str = "Use the legacy plugin skill instructions.";

    let server = responses::start_mock_server().await;
    let apps_server = AppsTestServer::mount_with_connector_name(&server, "Google Calendar").await?;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp1"), ev_completed("resp1")]),
    )
    .await;

    let codex_home = Arc::new(TempDir::new()?);
    let host_skill_dir = codex_home.path().join("skills/host-search");
    std::fs::create_dir_all(&host_skill_dir)?;
    let host_skill_path = host_skill_dir.join("SKILL.md");
    std::fs::write(
        &host_skill_path,
        format!(
            "---\nname: host-search\ndescription: inspect host data\n---\n\n{HOST_SKILL_BODY}\n"
        ),
    )?;
    let host_skill_path = dunce::canonicalize(host_skill_path)?;
    let plugin_root = codex_home.path().join("plugins/cache/test/sample/local");
    std::fs::create_dir_all(plugin_root.join(".codex-plugin"))?;
    std::fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"sample","description":"inspect sample data"}"#,
    )?;
    let plugin_skill_dir = plugin_root.join("skills/sample-search");
    std::fs::create_dir_all(&plugin_skill_dir)?;
    let plugin_skill_path = plugin_skill_dir.join("SKILL.md");
    std::fs::write(
        &plugin_skill_path,
        format!("---\ndescription: inspect sample data\n---\n\n{PLUGIN_SKILL_BODY}\n"),
    )?;
    let plugin_skill_path = dunce::canonicalize(plugin_skill_path)?;
    std::fs::write(
        plugin_root.join(".app.json"),
        r#"{"apps":{"sample":{"id":"calendar"}}}"#,
    )?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        "[features]\nplugins = true\n\n[plugins.\"sample@test\"]\nenabled = true\n",
    )?;

    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install(&mut extensions, |config: &Config| SkillsExtensionConfig {
        include_instructions: config.include_skill_instructions,
        catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
        omit_descriptions: false,
        max_context_tokens: config.skill_max_context_tokens,
        bundled_skills_enabled: config.bundled_skills_enabled(),
        cloud_skill_enabled: config.cloud_skill_enabled,
        shadow_selection_enabled: config.features.enabled(Feature::SkillSearch),
    });
    let mut builder = test_codex()
        .with_home(Arc::clone(&codex_home))
        .with_extensions(Arc::new(extensions.build()))
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_workspace_setup(|cwd, fs| async move {
            fs.create_directory(
                &PathUri::from_abs_path(&cwd),
                CreateDirectoryOptions { recursive: true, follow_symlinks: true },
                /*sandbox*/ None,
            )
            .await?;
            let repository = cwd.parent().expect("inner repository");
            let outer = repository.parent().expect("outer repository");
            for (root, name) in [(&repository, "repo-search"), (&outer, "outer-search")] {
                fs.write_file(
                    &PathUri::from_abs_path(&root.join(".git")),
                    b"gitdir: fixture\n".to_vec(),
                    Default::default(), /*sandbox*/ None,
                )
                .await?;
                let skill_dir = PathUri::from_abs_path(&root.join(".agents/skills").join(name));
                fs.create_directory(
                    &skill_dir,
                    CreateDirectoryOptions { recursive: true, follow_symlinks: true },
                    /*sandbox*/ None,
                )
                .await?;
                fs.write_file(
                    &skill_dir.join("SKILL.md")?,
                    format!(
                        "---\nname: {name}\ndescription: inspect repo data\n---\n\n{REPO_SKILL_BODY}\n"
                    )
                    .into_bytes(),
                    Default::default(), /*sandbox*/ None,
                )
                .await?;
            }
            Ok(())
        })
        .with_config(move |config| {
            config
                .features
                .enable(Feature::Apps)
                .expect("test config should allow feature update");
            config.chatgpt_base_url = apps_server.chatgpt_base_url;
            config.cwd = config.cwd.join("outer/inner/work");
            let repository = config.cwd.parent().expect("inner repository");
            let outer = repository.parent().expect("outer repository");
            let mut readable_paths = match repository_read_access {
                RepositoryReadAccess::Full => Vec::new(),
                RepositoryReadAccess::Repository => vec![repository],
                RepositoryReadAccess::OuterMarkerOnly | RepositoryReadAccess::NoMarkers => vec![
                    config.cwd.clone(),
                    repository.join(".agents/skills"),
                    outer.join(".agents/skills"),
                ],
            };
            if matches!(repository_read_access, RepositoryReadAccess::OuterMarkerOnly) {
                readable_paths.push(outer.join(".git"));
            }
            if !readable_paths.is_empty() {
                config.permissions.set_permission_profile(PermissionProfile::from_runtime_permissions(
                    &FileSystemSandboxPolicy::restricted(readable_paths.into_iter().map(|path| {
                        FileSystemSandboxEntry::new(
                            FileSystemPath::Path { path: PathUri::from_abs_path(&path) },
                            FileSystemAccessMode::Read,
                        )
                    }).collect()),
                    NetworkSandboxPolicy::Restricted,
                )).expect("repository read policy");
            }
        });
    let test = builder.build_with_auto_env(&server).await?;
    let repo_skill_path = test
        .fs()
        .canonicalize(
            &PathUri::from_abs_path(
                &test
                    .config
                    .cwd
                    .parent()
                    .expect("inner repository")
                    .join(".agents/skills/repo-search/SKILL.md"),
            ),
            /*sandbox*/ None,
        )
        .await?
        .to_abs_path()?
        .to_path_buf();

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            UserInput::Text {
                text: "use all skills".to_string(),
                text_elements: Vec::new(),
            },
            UserInput::Skill {
                name: "host-search".to_string(),
                path: host_skill_path.clone(),
            },
            UserInput::Skill {
                name: "repo-search".to_string(),
                path: repo_skill_path.clone(),
            },
            UserInput::Skill {
                name: "sample:sample-search".to_string(),
                path: plugin_skill_path.clone(),
            },
        ]))
        .await?;

    core_test_support::wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let request = response.single_request();
    let developer_messages = request.message_input_texts("developer");
    let developer_text = developer_messages.join("\n\n");
    let apps_pos = developer_text
        .find("## Apps")
        .expect("expected apps section in developer message");
    let skills_pos = developer_text
        .find("## Skills")
        .expect("expected skills section in developer message");
    let plugins_pos = developer_text
        .find("## Plugins")
        .expect("expected plugins section in developer message");
    assert!(
        skills_pos < apps_pos && apps_pos < plugins_pos,
        "expected Skills -> Apps -> Plugins order: {developer_messages:?}"
    );
    assert!(
        !developer_text.contains("`sample`: inspect sample data"),
        "did not expect plugin description in developer message: {developer_messages:?}"
    );
    assert!(
        developer_text.contains("skill entries are prefixed with `plugin_name:`"),
        "expected plugin skill naming guidance in developer message: {developer_messages:?}"
    );
    assert!(
        developer_text.contains("sample:sample-search: inspect sample data"),
        "expected namespaced plugin skill summary in developer message: {developer_messages:?}"
    );
    assert!(
        developer_text.contains("repo-search: inspect repo data"),
        "expected repo skill summary in developer message: {developer_messages:?}"
    );
    assert!(
        !developer_text.contains("outer-search:"),
        "hidden project markers must not expose containing-repository skills: {developer_messages:?}"
    );
    assert!(
        developer_text.contains("host-search: inspect host data"),
        "expected host skill summary in developer message: {developer_messages:?}"
    );

    let user_text = request.message_input_texts("user").join("\n");
    for (name, path, body) in [
        ("host-search", &host_skill_path, HOST_SKILL_BODY),
        ("repo-search", &repo_skill_path, REPO_SKILL_BODY),
        (
            "sample:sample-search",
            &plugin_skill_path,
            PLUGIN_SKILL_BODY,
        ),
    ] {
        assert!(
            user_text.contains(&format!("<skill>\n<name>{name}</name>")),
            "expected injected skill `{name}` in user input: {user_text}"
        );
        assert!(
            user_text.contains(path.to_string_lossy().as_ref()),
            "expected path for `{name}` in user input: {user_text}"
        );
        assert!(
            user_text.contains(body),
            "expected body for `{name}` in user input: {user_text}"
        );
    }

    Ok(())
}

#[derive(Clone, Copy)]
enum CachedRepositorySkillChange {
    ReplaceFileWithSymlink,
    ReplaceDirectoryWithSymlink,
}

/// Cached metadata never authorizes a live read after permissions or a skill's target changes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RepositoryGrant {
    Turn,
    Session,
    NewNestedRepository,
}

pub(super) async fn repository_skill_grant_history(
    case: RepositoryGrant,
) -> Result<Option<(Vec<responses::ResponsesRequest>, PathUri)>> {
    skip_if_no_network!(Ok(None));
    skip_if_target_windows!(
        Ok(None),
        "restricted reads require the elevated Windows sandbox backend, unavailable in this fixture"
    );
    let scope = match case {
        RepositoryGrant::Turn | RepositoryGrant::NewNestedRepository => PermissionGrantScope::Turn,
        RepositoryGrant::Session => PermissionGrantScope::Session,
    };
    let (extensions, _events) =
        catalog_extensions(SkillCatalog::default(), /*include_host_provider*/ true);
    let harness = TestCodexHarness::with_auto_env_builder(
        test_codex()
            .with_extensions(extensions)
            .with_model_info_override("gpt-5.5", |model| {
                model.include_skills_usage_instructions = false
            })
            .with_config(move |config| {
                configure_catalog_test(config);
                if scope == PermissionGrantScope::Turn {
                    config
                        .features
                        .enable(Feature::SkillCatalogDeltas)
                        .expect("catalog deltas");
                }
                config
                    .features
                    .enable(Feature::RequestPermissionsTool)
                    .expect("permission tool");
                config.permissions.approval_policy =
                    Constrained::allow_any(AskForApproval::OnRequest);
                config
                    .permissions
                    .set_permission_profile(PermissionProfile::from_runtime_permissions(
                        &FileSystemSandboxPolicy::restricted(Vec::new()),
                        NetworkSandboxPolicy::Restricted,
                    ))
                    .expect("no initial filesystem access");
            }),
    )
    .await?;
    harness.write_file(
        ".agents/skills/approved-skill/SKILL.md",
        "---\nname: approved-skill\ndescription: Approved repository instructions.\n---\n\nApproved skill body.",
    ).await?;
    let test = harness.test();
    let nested = case == RepositoryGrant::NewNestedRepository;
    let mut workspace = test.executor_environment().request();
    if nested {
        // The parent initially owns the skill. Add the inner marker while approval is pending.
        harness.write_file(".git", "").await?;
        harness.write_file("nested/README.md", "").await?;
        workspace.cwd = workspace.cwd.join("nested")?;
    }
    let skill_root = test
        .fs()
        .canonicalize(
            &test
                .executor_environment()
                .selection()
                .cwd
                .join(".agents/skills")?,
            /*sandbox*/ None,
        )
        .await?;
    let permissions = RequestPermissionProfile {
        file_system: Some(FileSystemPermissions {
            entries: vec![FileSystemSandboxEntry::new(
                FileSystemPath::Path {
                    path: skill_root.clone(),
                },
                FileSystemAccessMode::Read,
            )],
            glob_scan_max_depth: None,
        }),
        ..Default::default()
    };
    let grant = |id| {
        sse(vec![
            ev_response_created(id),
            responses::ev_function_call(
                id,
                "request_permissions",
                &json!({"reason": "Read repository skills", "permissions": permissions})
                    .to_string(),
            ),
            ev_completed(id),
        ])
    };
    let complete = |id| sse(vec![ev_response_created(id), ev_completed(id)]);
    let reapprove = case == RepositoryGrant::Turn;
    let mut steps = vec![grant("grant-skills"), complete("granted")];
    if reapprove {
        steps.push(grant("reapprove-skills"));
    }
    steps.push(complete("next-turn"));
    let responses = responses::mount_sse_sequence(harness.server(), steps).await;
    for (text, needs_approval) in [
        ("Request access to the repository skills.", true),
        ("Use $approved-skill.", reapprove),
    ] {
        let mut turn = TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.to_string(),
            text_elements: Vec::new(),
        }]);
        if nested {
            turn.thread_settings.environments = Some(TurnEnvironmentRequests::new(
                test.config.cwd.clone(),
                vec![workspace.clone()],
            ));
        }
        test.codex.start_or_steer_turn(turn).await?;
        if needs_approval {
            let event = wait_for_event(&test.codex, |event| {
                matches!(
                    event,
                    EventMsg::RequestPermissions(_) | EventMsg::TurnComplete(_)
                )
            })
            .await;
            let EventMsg::RequestPermissions(request) = event else {
                panic!("expected permission request: {event:?}");
            };
            assert_eq!(request.permissions, permissions);
            if nested {
                harness.write_file("nested/.git", "").await?;
            }
            test.codex
                .submit(Op::RequestPermissionsResponse {
                    id: request.call_id,
                    response: RequestPermissionsResponse {
                        permissions: permissions.clone(),
                        scope,
                        strict_auto_review: false,
                    },
                })
                .await?;
        }
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
    }
    let requests = responses.requests();
    let advertised = requests
        .iter()
        .map(|request| {
            request
                .message_input_texts("developer")
                .join("\n")
                .contains("- approved-skill:")
        })
        .collect::<Vec<_>>();
    // Earlier catalog entries remain in the request history after access expires.
    let expected: &[bool] = match case {
        RepositoryGrant::Turn => &[false, true, true, true],
        RepositoryGrant::Session => &[false, true, true],
        RepositoryGrant::NewNestedRepository => &[false, false, false],
    };
    assert_eq!(advertised, expected);
    assert_eq!(
        requests[2]
            .message_input_texts("user")
            .join("\n")
            .contains("Approved skill body."),
        scope == PermissionGrantScope::Session,
    );
    Ok(Some((requests, skill_root)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_plugin_skill_prompt_stays_bounded_without_skills_extension() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp1"), ev_completed("resp1")]),
    )
    .await;

    let codex_home = Arc::new(TempDir::new()?);
    let plugin_root = codex_home
        .path()
        .join("plugins/cache/test/acme.tools/local");
    let skill_dir = plugin_root.join("skills/review");
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(
        plugin_root.join("plugin.json"),
        r#"{"$schema":"https://agent-plugins.org/schemas/1.0.0/plugin.schema.json","name":"acme.tools","extensions":{"com.openai":{"interface":{"displayName":"Acme Developer Tools"}}}}"#,
    )?;
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!(
            "---\nname: review\ndescription: Review code\n---\n\n{}\nAGENT_SKILL_TRUNCATED_TAIL\n",
            "x".repeat(9_000)
        ),
    )?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        "[features]\nplugins = true\n\n[plugins.\"acme.tools@test\"]\nenabled = true\n",
    )?;
    let skill_path = dunce::canonicalize(skill_dir.join("SKILL.md"))?;
    let mut builder = test_codex().with_home(codex_home);
    let test = builder.build_with_auto_env(&server).await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Skill {
            name: "acme.tools:review".into(),
            path: skill_path,
        }]))
        .await?;
    let warning = core_test_support::wait_for_event(&test.codex, |event| {
        matches!(
            event,
            EventMsg::Warning(warning)
                if warning.message.contains("main prompt context limit")
        )
    })
    .await;
    core_test_support::wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let user_text = response
        .single_request()
        .message_input_texts("user")
        .join("\n");
    assert!(user_text.contains("acme.tools:review"));
    assert!(!user_text.contains("AGENT_SKILL_TRUNCATED_TAIL"));
    let EventMsg::Warning(warning) = warning else {
        unreachable!("wait_for_event matched an Agent skill truncation warning")
    };
    assert!(warning.message.contains("acme.tools:review"));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_skill_prompt_precedes_plugin_instructions() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;

    let codex_home = Arc::new(TempDir::new()?);
    let plugin_root = codex_home.path().join("plugins/cache/test/sample/local");
    let skill_dir = plugin_root.join("skills/sample-search");
    std::fs::create_dir_all(plugin_root.join(".codex-plugin"))?;
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(
        plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"sample","description":"inspect sample data"}"#,
    )?;
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: inspect sample data\n---\n\n# body\n",
    )?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        "[features]\nplugins = true\nsimplified_selection_hints = true\n\n[plugins.\"sample@test\"]\nenabled = true\n",
    )?;
    let skill_path = dunce::canonicalize(skill_dir.join("SKILL.md"))?;
    let (extensions, _) =
        catalog_extensions(SkillCatalog::default(), /*include_host_provider*/ true);
    let mut builder = test_codex()
        .with_home(codex_home)
        .with_extensions(extensions);
    let test = builder.build_with_auto_env(&server).await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            UserInput::Skill {
                name: "sample:sample-search".to_string(),
                path: skill_path,
            },
            UserInput::Mention {
                name: "sample".to_string(),
                path: "plugin://sample@test".to_string(),
            },
        ]))
        .await?;
    core_test_support::wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let input = response.single_request().input();
    let prompt_position = |expected: &str| {
        input
            .iter()
            .position(|item| {
                item["content"].as_array().is_some_and(|content| {
                    content.iter().any(|part| {
                        part["text"]
                            .as_str()
                            .is_some_and(|text| text.contains(expected))
                    })
                })
            })
            .unwrap_or_else(|| panic!("missing prompt containing `{expected}`: {input:?}"))
    };
    let skill_position = prompt_position("<skill>\n<name>sample:sample-search</name>");
    let plugin_position = prompt_position("The user selected the `sample` plugin.");
    assert_eq!(input[plugin_position]["role"], "developer");
    assert!(
        skill_position < plugin_position,
        "host skill prompts should precede plugin instructions: {input:?}"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_aliases_executor_skill_roots() -> Result<()> {
    const SKILL_ROOT: &str =
        "skill://integration-executor/workspace/plugins/cache/executor-plugin/1.0.0/skills";

    let server = responses::start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let catalog = SkillCatalog {
        is_partial: false,
        entries: ["search", "review", "summarize"]
            .into_iter()
            .map(|name| {
                let resource = format!("{SKILL_ROOT}/{name}/SKILL.md");
                SkillCatalogEntry::new(
                    SkillPackageId(format!("{SKILL_ROOT}/{name}")),
                    SkillAuthority::new(SkillSourceKind::Executor, "integration-executor"),
                    name,
                    "Inspect executor resources.",
                    SkillResourceId::new(resource.clone()),
                )
                .with_display_path(resource)
                .with_alias_root(SKILL_ROOT)
            })
            .collect(),
        warnings: Vec::new(),
    };
    let (extensions, _) = catalog_extensions(catalog, /*include_host_provider*/ false);
    let mut builder = test_codex()
        .with_extensions(extensions)
        .with_model_info_override("gpt-5.6-sol", |model_info| {
            model_info.context_window = Some(3_000);
            model_info.max_context_window = None;
        })
        .with_config(configure_catalog_test);
    let test = builder.build_with_auto_env(&server).await?;

    test.submit_turn("Inspect the available skills.").await?;

    let developer_text = response
        .single_request()
        .message_input_texts("developer")
        .join("\n");
    assert!(
        developer_text.contains(&format!("- `e0` = `{SKILL_ROOT}`")),
        "model request should include the executor skill root: {developer_text}"
    );
    assert!(
        developer_text.contains("executor package: e0/search"),
        "model request should include the aliased executor skill: {developer_text}"
    );
    let executor_catalog = developer_text
        .split("<skills_instructions>")
        .filter_map(|fragment| fragment.split_once("</skills_instructions>"))
        .map(|(fragment, _)| fragment)
        .find(|fragment| fragment.contains("executor package: e0/search"))
        .expect("model request should include an executor skills catalog");
    assert!(
        executor_catalog.contains("Read a skill package directly with `skills.read"),
        "Sol should receive direct-read instructions for executor skills: {executor_catalog}"
    );
    assert!(
        !executor_catalog.contains("### How to use skills"),
        "Sol should omit optional skill usage instructions: {executor_catalog}"
    );
    assert!(
        !executor_catalog.contains("- Root aliases: Pass short package locators directly"),
        "Sol should not include optional resource-alias instructions: {executor_catalog}"
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum ExecutorReferenceRead {
    Allowed,
    Denied,
    Granted,
    Continuation,
    EditedContinuation,
    DeniedContinuation,
}

/// Live references and continuation pages use the step's captured permissions after discovery
/// materialized the main prompt. Continuations preserve the cached snapshot across file edits.
#[test_case(ExecutorReferenceRead::Allowed; "full disk read")]
#[test_case(ExecutorReferenceRead::Denied; "denied reference")]
#[test_case(ExecutorReferenceRead::Granted; "grant captured by the next model step")]
#[test_case(ExecutorReferenceRead::Continuation; "unchanged continuation")]
#[test_case(ExecutorReferenceRead::EditedContinuation; "edited continuation")]
#[test_case(ExecutorReferenceRead::DeniedContinuation; "denied continuation")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executor_skill_tool_reads_references_under_current_permissions(
    read: ExecutorReferenceRead,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    if matches!(
        read,
        ExecutorReferenceRead::Denied
            | ExecutorReferenceRead::Granted
            | ExecutorReferenceRead::DeniedContinuation
    ) {
        skip_if_target_windows!(
            Ok(()),
            "restricted reads require the elevated Windows sandbox backend, unavailable in this fixture"
        );
    }

    const REFERENCE_CONTENTS: &str = "Live executor reference instructions.";
    let contents = match read {
        ExecutorReferenceRead::Allowed
        | ExecutorReferenceRead::Denied
        | ExecutorReferenceRead::Granted => REFERENCE_CONTENTS.to_string(),
        ExecutorReferenceRead::Continuation
        | ExecutorReferenceRead::EditedContinuation
        | ExecutorReferenceRead::DeniedContinuation => "reference line\n".repeat(800),
    };
    let restricted_path_access = match read {
        ExecutorReferenceRead::Denied => FileSystemAccessMode::Deny,
        ExecutorReferenceRead::Allowed
        | ExecutorReferenceRead::Granted
        | ExecutorReferenceRead::Continuation
        | ExecutorReferenceRead::EditedContinuation
        | ExecutorReferenceRead::DeniedContinuation => FileSystemAccessMode::Read,
    };
    let server = responses::start_mock_server().await;
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    install_with_providers(
        &mut extensions,
        SkillProviders::new().with_executor_provider(Arc::new(
            ExecutorSkillProvider::new_with_restriction_product(/*restriction_product*/ None),
        )),
        |config: &Config| SkillsExtensionConfig {
            include_instructions: config.include_skill_instructions,
            catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
            omit_descriptions: false,
            max_context_tokens: config.skill_max_context_tokens,
            bundled_skills_enabled: false,
            cloud_skill_enabled: false,
            shadow_selection_enabled: false,
        },
    );
    let mut builder = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_model_info_override("gpt-5.4", |model_info| {
            model_info.truncation_policy = TruncationPolicyConfig::bytes(/*limit*/ 8192);
        })
        .with_config(configure_catalog_test);
    let test = builder.build_with_auto_env(&server).await?;
    let selection = test
        .codex
        .environment_selections()
        .await
        .into_iter()
        .next()
        .expect("thread should select an executor environment");
    let file_system = test.fs();
    let skill_dir = selection.cwd.join("skill")?;
    file_system
        .create_directory(
            &skill_dir,
            CreateDirectoryOptions {
                recursive: true,
                follow_symlinks: true,
            },
            /*sandbox*/ None,
        )
        .await?;
    // Discovery retains the selected root's spelling, including macOS /var aliases.
    // Only permission entries should use the canonical path.
    let policy_skill_dir = file_system
        .canonicalize(&skill_dir, /*sandbox*/ None)
        .await?;
    for (name, contents) in [
        (
            "SKILL.md",
            "---\nname: skill\ndescription: Read executor references.\n---\n\nRead reference.md.\n",
        ),
        ("reference.md", contents.as_str()),
    ] {
        let directory = if name == "reference.md" && matches!(read, ExecutorReferenceRead::Granted)
        {
            &selection.cwd
        } else {
            &skill_dir
        };
        file_system
            .write_file(
                &directory.join(name)?,
                contents.as_bytes().to_vec(),
                Default::default(),
                /*sandbox*/ None,
            )
            .await?;
    }
    if matches!(read, ExecutorReferenceRead::Granted) {
        // The package directory must be listable for discovery. Put the reference outside it so
        // it still requires a separate grant; create the link on the executor, including remotely.
        let process = test
            .executor_environment()
            .environment()
            .get_exec_backend()
            .start(ExecParams {
                process_id: ProcessId::from("link-grant-reference"),
                metadata: None,
                argv: ["/bin/ln", "-s", "../reference.md", "skill/reference.md"]
                    .map(str::to_string)
                    .to_vec(),
                cwd: selection.cwd.clone(),
                env_policy: None,
                shell_snapshot: None,
                env: Default::default(),
                tty: false,
                pipe_stdin: false,
                arg0: None,
                sandbox: None,
                enforce_managed_network: false,
                managed_network: None,
                network_proxy: None,
            })
            .await?
            .process;
        let mut events = process.subscribe_events();
        loop {
            match events.recv().await? {
                ExecProcessEvent::Exited { exit_code, .. } => {
                    assert_eq!(exit_code, 0, "link the reference on the executor");
                    break;
                }
                ExecProcessEvent::Output(_) => {}
                event @ (ExecProcessEvent::Closed { .. } | ExecProcessEvent::Failed(_)) => {
                    panic!("reference symlink process did not exit: {event:?}")
                }
            }
        }
    }
    let package = format!(
        "skill://reference-root/{}",
        skill_dir
            .inferred_native_path_string()
            .replace('\\', "/")
            .trim_start_matches('/')
    );
    let resource = format!("{package}/reference.md");
    let mut thread_extension_init = ExtensionDataInit::new();
    thread_extension_init.insert(vec![SelectedCapabilityRoot {
        id: "reference-root".to_string(),
        location: CapabilityRootLocation::Environment {
            environment_id: selection.environment_id.clone(),
            path: if matches!(read, ExecutorReferenceRead::Granted) {
                skill_dir.clone()
            } else {
                selection.cwd.clone()
            },
        },
    }]);
    let mut config = test.config.clone();
    if matches!(read, ExecutorReferenceRead::Granted) {
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        config.features.enable(Feature::RequestPermissionsTool)?;
    }
    let (root_access, restricted_path) = if matches!(read, ExecutorReferenceRead::Granted) {
        (FileSystemAccessMode::Deny, policy_skill_dir.clone())
    } else {
        (
            FileSystemAccessMode::Read,
            policy_skill_dir.join("reference.md")?,
        )
    };
    config
        .permissions
        .set_permission_profile(PermissionProfile::from_runtime_permissions(
            &FileSystemSandboxPolicy::restricted(vec![
                FileSystemSandboxEntry::new(
                    FileSystemPath::Special {
                        value: FileSystemSpecialPath::Root,
                    },
                    root_access,
                ),
                FileSystemSandboxEntry::new(
                    FileSystemPath::Path {
                        path: restricted_path,
                    },
                    restricted_path_access,
                ),
            ]),
            NetworkSandboxPolicy::Restricted,
        ))?;
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            environments: Some(vec![selection.into_request()]),
            thread_extension_init,
            ..StartThreadOptions::new(config)
        })
        .await?;
    let requested_permissions = RequestPermissionProfile {
        file_system: Some(FileSystemPermissions::from_read_write_path_uris(
            Some(vec![if matches!(read, ExecutorReferenceRead::Granted) {
                policy_skill_dir
                    .parent()
                    .expect("skill directory has a parent")
                    .join("reference.md")?
            } else {
                policy_skill_dir.join("reference.md")?
            }]),
            /*write*/ None,
        )),
        ..Default::default()
    };
    let mut response_sequence = Vec::new();
    if matches!(read, ExecutorReferenceRead::Granted) {
        // Separate responses ensure the denied read finishes before approval can be requested.
        response_sequence.push(sse(vec![
            ev_response_created("resp-before-grant"),
            responses::ev_function_call_with_namespace(
                "read-before-grant",
                "skills",
                "read",
                &json!({"package": package, "resource": resource}).to_string(),
            ),
            ev_completed("resp-before-grant"),
        ]));
        response_sequence.push(sse(vec![
            ev_response_created("resp-grant"),
            responses::ev_function_call(
                "grant-reference",
                "request_permissions",
                &json!({"reason": "Read", "permissions": requested_permissions}).to_string(),
            ),
            ev_completed("resp-grant"),
        ]));
    }
    // The next model step captures any newly approved permissions.
    response_sequence.push(sse(vec![
        ev_response_created("resp-read"),
        responses::ev_function_call_with_namespace(
            "read-reference",
            "skills",
            "read",
            &json!({ "package": package, "resource": resource }).to_string(),
        ),
        ev_completed("resp-read"),
    ]));
    response_sequence.push(sse(vec![
        ev_response_created("resp-2"),
        ev_completed("resp-2"),
    ]));
    let response = responses::mount_sse_sequence(&server, response_sequence).await;
    thread
        .thread
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Read the executor skill reference.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    if matches!(read, ExecutorReferenceRead::Granted) {
        let event = wait_for_event(&thread.thread, |event| {
            matches!(
                event,
                EventMsg::RequestPermissions(_) | EventMsg::TurnComplete(_)
            )
        })
        .await;
        let EventMsg::RequestPermissions(request) = event else {
            panic!("expected request_permissions before completion: {event:?}");
        };
        thread
            .thread
            .submit(Op::RequestPermissionsResponse {
                id: request.call_id,
                response: RequestPermissionsResponse {
                    permissions: requested_permissions,
                    scope: PermissionGrantScope::Turn,
                    strict_auto_review: false,
                },
            })
            .await?;
    }
    wait_for_event(&thread.thread, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    let output = response
        .requests()
        .last()
        .expect("final model request includes the reference read")
        .function_call_output_text("read-reference")
        .expect("skills.read should return a tool result");
    if matches!(read, ExecutorReferenceRead::Granted) {
        assert_eq!(
            response.requests()[1]
                .function_call_output_text("read-before-grant")
                .expect("the earlier skills.read should return a tool result"),
            "failed to read skill resource",
        );
    }
    if matches!(read, ExecutorReferenceRead::Denied) {
        assert_eq!(output, "failed to read skill resource");
    } else if matches!(
        read,
        ExecutorReferenceRead::Allowed | ExecutorReferenceRead::Granted
    ) {
        assert_eq!(
            serde_json::from_str::<Value>(&output)?,
            json!({
                "resource": resource,
                "contents": contents,
                "skill_root": skill_dir.inferred_native_path_string(),
                "next_cursor": null,
            })
        );
    } else {
        let page: Value = serde_json::from_str(&output)?;
        let cursor = page["next_cursor"]
            .as_str()
            .expect("reference needs another page");
        let first_contents = page["contents"].as_str().expect("first page contents");
        assert_eq!(
            page,
            json!({
                "resource": resource,
                "contents": &contents[..first_contents.len()],
                "skill_root": skill_dir.inferred_native_path_string(),
                "next_cursor": cursor,
            })
        );
        if matches!(read, ExecutorReferenceRead::EditedContinuation) {
            file_system
                .write_file(
                    &skill_dir.join("reference.md")?,
                    b"edited reference".to_vec(),
                    Default::default(),
                    /*sandbox*/ None,
                )
                .await?;
        }
        let response = responses::mount_sse_sequence(
            &server,
            vec![
                sse(vec![
                    ev_response_created("resp-3"),
                    responses::ev_function_call_with_namespace(
                        "continue-reference",
                        "skills",
                        "read",
                        &json!({"package": package, "resource": resource, "cursor": cursor})
                            .to_string(),
                    ),
                    ev_completed("resp-3"),
                ]),
                sse(vec![ev_response_created("resp-4"), ev_completed("resp-4")]),
            ],
        )
        .await;
        let mut input = TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Read the next page of the executor reference.".to_string(),
            text_elements: Vec::new(),
        }]);
        if matches!(read, ExecutorReferenceRead::DeniedContinuation) {
            let permissions = PermissionProfile::from_runtime_permissions(
                &FileSystemSandboxPolicy::restricted(vec![
                    FileSystemSandboxEntry::new(
                        FileSystemPath::Special {
                            value: FileSystemSpecialPath::Root,
                        },
                        FileSystemAccessMode::Read,
                    ),
                    FileSystemSandboxEntry::new(
                        FileSystemPath::Path {
                            path: policy_skill_dir.join("reference.md")?,
                        },
                        FileSystemAccessMode::Deny,
                    ),
                ]),
                NetworkSandboxPolicy::Restricted,
            );
            let (sandbox_policy, permission_profile) =
                turn_permission_fields(permissions, test.config.cwd.as_path());
            input = input.with_thread_settings(ThreadSettingsOverrides {
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            });
        }
        thread.thread.start_or_steer_turn(input).await?;
        wait_for_event(&thread.thread, |event| {
            matches!(event, EventMsg::TurnComplete(_))
        })
        .await;
        let output = response.requests()[1]
            .function_call_output_text("continue-reference")
            .expect("skills.read continuation should return a tool result");
        match read {
            ExecutorReferenceRead::Continuation | ExecutorReferenceRead::EditedContinuation => {
                assert_eq!(
                    serde_json::from_str::<Value>(&output)?,
                    json!({
                        "resource": resource,
                        "contents": &contents[first_contents.len()..],
                        "skill_root": skill_dir.inferred_native_path_string(),
                        "next_cursor": null,
                    })
                )
            }
            ExecutorReferenceRead::DeniedContinuation => {
                assert_eq!(output, "failed to read skill resource")
            }
            ExecutorReferenceRead::Allowed
            | ExecutorReferenceRead::Denied
            | ExecutorReferenceRead::Granted => {
                unreachable!("single-page cases handled above")
            }
        }
    }
    Ok(())
}

/// Live executor prompts reject oversized resources without rewriting earlier injected content.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_executor_skill_prompt_rejects_oversized_resource() -> Result<()> {
    skip_if_no_network!(Ok(()));

    const FIRST_BODY: &str = "Instructions from the allowed live read.";
    let server = responses::start_mock_server().await;
    let environment = test_env().await?;
    let environment_id = environment.selection().environment_id.clone();
    let skill_path = environment.selection().cwd.join("SKILL.md")?;
    let file_system = environment.environment().get_filesystem();
    file_system
        .write_file(
            &skill_path,
            FIRST_BODY.as_bytes().to_vec(),
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    let catalog = SkillCatalog {
        is_partial: false,
        entries: vec![SkillCatalogEntry::new(
            SkillPackageId("skill://prompt-limit/live".to_string()),
            SkillAuthority::new(SkillSourceKind::Executor, "prompt-limit"),
            "live",
            "Read executor instructions.",
            SkillResourceId::environment(
                "skill://prompt-limit/live/SKILL.md",
                &environment_id,
                skill_path.clone(),
            ),
        )],
        warnings: Vec::new(),
    };
    let (event_tx, event_rx) = std::sync::mpsc::channel();
    let mut extensions =
        ExtensionRegistryBuilder::<Config>::with_event_sink(Arc::new(ChannelEventSink(event_tx)));
    install_with_providers(
        &mut extensions,
        SkillProviders::new()
            .with_executor_provider(Arc::new(CatalogSkillProvider { catalog }))
            .with_executor_provider(Arc::new(
                ExecutorSkillProvider::new_with_restriction_product(
                    /*restriction_product*/ None,
                ),
            )),
        |config: &Config| SkillsExtensionConfig {
            include_instructions: config.include_skill_instructions,
            catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
            omit_descriptions: false,
            max_context_tokens: config.skill_max_context_tokens,
            bundled_skills_enabled: false,
            cloud_skill_enabled: false,
            shadow_selection_enabled: false,
        },
    );
    let mut builder = test_codex()
        .with_extensions(Arc::new(extensions.build()))
        .with_config(configure_catalog_test);
    let test = builder.build_with_environment(&server, environment).await?;
    let first_response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    test.submit_turn("$live").await?;
    let expected_prompts = vec![format!(
        "<skill>\n<name>live</name>\n<path>skill://prompt-limit/live/SKILL.md</path>\n{FIRST_BODY}\n</skill>"
    )];
    let first_prompts = first_response
        .single_request()
        .message_input_texts("user")
        .into_iter()
        .filter(|text| text.starts_with("<skill>"))
        .collect::<Vec<_>>();
    assert_eq!(first_prompts, expected_prompts);

    file_system
        .write_file(
            &skill_path,
            vec![b'x'; 1024 * 1024 + 1],
            Default::default(),
            /*sandbox*/ None,
        )
        .await?;
    let second_response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-2"), ev_completed("resp-2")]),
    )
    .await;
    test.submit_turn("$live").await?;
    let prompts = second_response
        .single_request()
        .message_input_texts("user")
        .into_iter()
        .filter(|text| text.starts_with("<skill>"))
        .collect::<Vec<_>>();
    assert_eq!(prompts, expected_prompts);
    let warnings = event_rx
        .try_iter()
        .filter_map(|event| match event {
            CapturedExtensionEvent::Warning(warning) => Some(warning.message),
            CapturedExtensionEvent::Event(_) => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(warnings, vec![
        "Failed to load skill `live`: executor skill resource skill://prompt-limit/live/SKILL.md exceeds 1048576 bytes".to_string()
    ]);
    Ok(())
}

async fn assert_catalog_model_switch(max_context_tokens: Option<usize>) -> Result<()> {
    const MODEL_A: &str = "skills-model-a";
    const MODEL_B: &str = "skills-model-b";
    let server = responses::start_mock_server().await;
    let response = responses::mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_response_created("resp-a"),
                responses::ev_function_call(
                    "plan",
                    "update_plan",
                    &json!({
                        "plan": [{"step": "Inspect skills", "status": "completed"}]
                    })
                    .to_string(),
                ),
                ev_completed("resp-a"),
            ]),
            sse(vec![ev_response_created("resp-b"), ev_completed("resp-b")]),
        ],
    )
    .await;
    let codex_home = Arc::new(TempDir::new()?);
    // Use the normal metrics sink to verify core's model attribution.
    let telemetry = OtelProvider::try_new(&OtelSettings {
        headers_helper: None,
        http_client_factory: codex_core::test_support::default_http_client_factory(),
        environment: "test".to_string(),
        service_name: "skills-model-switch".to_string(),
        service_version: env!("CARGO_PKG_VERSION").to_string(),
        codex_home: codex_home.path().to_path_buf(),
        exporter: OtelExporter::None,
        trace_exporter: OtelExporter::None,
        metrics_exporter: OtelExporter::OtlpHttp {
            endpoint: format!("{}/metrics", server.uri()),
            headers: Default::default(),
            protocol: OtelHttpProtocol::Json,
            tls: None,
        },
        runtime_metrics: true,
        span_attributes: Default::default(),
        tracestate: Default::default(),
    })
    .map_err(|error| anyhow::anyhow!("{error}"))?
    .expect("metrics provider");
    let skill_count = 800;
    let catalog = SkillCatalog {
        is_partial: false,
        entries: (0..skill_count)
            .map(|index| {
                let name = format!("skill-{index:03}");
                SkillCatalogEntry::new(
                    SkillPackageId(format!("test/{name}")),
                    SkillAuthority::new(SkillSourceKind::Host, "test"),
                    name.clone(),
                    "A description long enough to keep the catalog under sustained budget pressure.",
                    SkillResourceId::new(format!("{name}/SKILL.md")),
                )
                .with_display_path(format!("skill://test/{name}/SKILL.md"))
            })
            .collect(),
        warnings: Vec::new(),
    };
    let (started, mut discovery) = tokio::sync::mpsc::unbounded_channel();
    let provider = Arc::new(PausedCatalogSkillProvider {
        inner: CatalogSkillProvider { catalog },
        first_discovery: AtomicBool::new(/*v*/ true),
        started,
        resume: tokio::sync::Semaphore::new(/*permits*/ 0),
    });
    let (event_tx, event_rx) = std::sync::mpsc::channel();
    let mut extensions =
        ExtensionRegistryBuilder::<Config>::with_event_sink(Arc::new(ChannelEventSink(event_tx)));
    install_with_providers(
        &mut extensions,
        SkillProviders::new().with_host_provider(provider.clone()),
        |config: &Config| SkillsExtensionConfig {
            include_instructions: config.include_skill_instructions,
            catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
            omit_descriptions: false,
            max_context_tokens: config.skill_max_context_tokens,
            bundled_skills_enabled: false,
            cloud_skill_enabled: false,
            shadow_selection_enabled: false,
        },
    );
    let mut builder = test_codex()
        .with_home(codex_home)
        .with_model(MODEL_A)
        .with_extensions(Arc::new(extensions.build()))
        .with_config(move |config| {
            configure_catalog_test(config);
            config
                .features
                .enable(Feature::StepModelSwitching)
                .expect("model switching");
            config.skill_max_context_tokens =
                max_context_tokens.and_then(std::num::NonZeroUsize::new);
            let template = bundled_models_response()
                .expect("bundled models")
                .models
                .into_iter()
                .find(|model| model.slug == "gpt-5.5")
                .expect("gpt-5.5");
            config.model_catalog = Some(ModelsResponse {
                models: [
                    (MODEL_A, Some(10_000), None, false),
                    (MODEL_B, None, Some(400_000), true),
                ]
                .into_iter()
                .map(|(slug, window, max_window, usage)| {
                    let mut model = template.clone();
                    model.slug = slug.to_string();
                    model.context_window = window;
                    model.max_context_window = max_window;
                    // Distinguish the resolved window from the smaller usable limit.
                    model.effective_context_window_percent = 50;
                    model.include_skills_usage_instructions = usage;
                    model
                })
                .collect(),
            });
        });
    let test = builder.build_with_auto_env(&server).await?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Inspect the available skills.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let turn_id = tokio::time::timeout(Duration::from_secs(/*secs*/ 10), discovery.recv())
        .await?
        .expect("A catalog discovery started");
    let (reply, outcome) = tokio::sync::oneshot::channel();
    test.codex
        .submit(Op::TurnSettings {
            turn_id,
            update: TurnSettingsUpdate {
                model: Some(MODEL_B.to_string()),
                ..Default::default()
            },
            reply,
        })
        .await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(/*secs*/ 10), outcome).await??,
        TurnSettingsUpdateOutcome::Applied
    );
    provider.resume.add_permits(/*n*/ 1);
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let requests = response.requests();
    assert_eq!(requests.len(), 2);
    let mut included_counts = Vec::new();
    for (request, (model, default_budget, include_usage)) in requests
        .iter()
        .zip([(MODEL_A, 200, false), (MODEL_B, 8_000, true)])
    {
        assert_eq!(request.body_json()["model"], model);
        let developer_texts = request.message_input_texts("developer");
        // B retains A in history and appends its own changed catalog.
        let catalog_text = developer_texts
            .iter()
            .rev()
            .find(|text| text.contains("skill://test/"))
            .expect("catalog in provider request");
        assert_eq!(
            catalog_text.contains("### How to use skills"),
            include_usage
        );
        let metadata_lines = catalog_text
            .lines()
            .skip_while(|line| *line != "### Available skills")
            .skip(/*n*/ 1)
            .take_while(|line| !line.starts_with("### "))
            .filter(|line| line.starts_with("- "))
            .collect::<Vec<_>>();
        let metadata_cost = metadata_lines
            .iter()
            .map(|line| approx_token_count(&format!("{line}\n")))
            .sum::<usize>();
        let budget = max_context_tokens.unwrap_or(default_budget);
        assert!(
            metadata_cost <= budget,
            "catalog cost {metadata_cost} exceeds {budget}"
        );
        assert!(
            metadata_cost > budget / 2,
            "catalog incorrectly used the usable inference limit"
        );
        let included_count = metadata_lines
            .iter()
            .filter(|line| line.starts_with("- skill-"))
            .count();
        assert!(included_count > 0 && included_count < skill_count);
        assert!(!catalog_text.contains(
            "A description long enough to keep the catalog under sustained budget pressure."
        ));
        included_counts.push(included_count);
    }
    if max_context_tokens.is_some() {
        assert_eq!(included_counts[0], included_counts[1]);
    } else {
        assert!(included_counts[0] < included_counts[1]);
    }
    let warnings = event_rx
        .try_iter()
        .map(|event| event.into_warning().message)
        .collect::<Vec<_>>();
    let mut expected_warnings = included_counts
        .iter()
        .map(|count| {
            format!(
                "Exceeded skills context budget. All skill descriptions were removed and {} additional skills were not included in the model-visible skills list.",
                skill_count - count,
            )
        })
        .collect::<Vec<_>>();
    expected_warnings.dedup();
    assert_eq!(warnings, expected_warnings);

    let snapshot = telemetry.metrics().expect("metrics client").snapshot()?;
    let metric = snapshot
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        .find(|metric| metric.name() == THREAD_SKILLS_KEPT_TOTAL_METRIC)
        .expect("catalog metrics");
    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() else {
        panic!("catalog metric should be a histogram");
    };
    let mut samples = histogram
        .data_points()
        .filter_map(|point| {
            let attributes = point
                .attributes()
                .map(|attribute| (attribute.key.as_str(), attribute.value.as_str().to_string()))
                .collect::<std::collections::BTreeMap<_, _>>();
            (attributes.get("catalog_surface").map(String::as_str) == Some("host_world_state")
                && matches!(
                    attributes.get("model").map(String::as_str),
                    Some(MODEL_A | MODEL_B)
                ))
            .then(|| (attributes["model"].clone(), point.count(), point.sum()))
        })
        .collect::<Vec<_>>();
    samples.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        samples,
        vec![
            (MODEL_A.to_string(), 1, included_counts[0] as f64),
            (MODEL_B.to_string(), 1, included_counts[1] as f64),
        ]
    );
    telemetry
        .shutdown_with_timeout(Duration::from_secs(/*secs*/ 5))
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_shortens_host_only_catalog_with_the_full_budget() -> Result<()> {
    let (developer_texts, _) =
        rendered_catalogs(&HOST_CATALOG, &[], SHORTENING_CONTEXT_WINDOW).await?;
    let host_lines = skill_lines(catalog_text(&developer_texts, "host"), "host");

    assert_shortened_descriptions(&host_lines, &HOST_CATALOG);
    assert!(metadata_cost(&host_lines) <= 240);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_shares_catalog_budget_across_host_and_executor_sections() -> Result<()> {
    let (developer_texts, _) =
        rendered_catalogs(&HOST_CATALOG, &EXECUTOR_CATALOG, SHORTENING_CONTEXT_WINDOW).await?;
    let host_lines = skill_lines(catalog_text(&developer_texts, "host"), "host");
    let executor_lines = skill_lines(catalog_text(&developer_texts, "exec"), "exec");
    let combined_lines = host_lines
        .iter()
        .chain(executor_lines.iter())
        .copied()
        .collect::<Vec<_>>();

    assert_shortened_descriptions(&host_lines, &HOST_CATALOG);
    assert_shortened_descriptions(&executor_lines, &EXECUTOR_CATALOG);
    assert!(metadata_cost(&combined_lines) <= 240);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn production_turn_uses_configured_skill_catalog_token_budget() -> Result<()> {
    let server = responses::start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let codex_home = Arc::new(TempDir::new()?);
    std::fs::write(
        codex_home.path().join("config.toml"),
        "[skills]\nmax_context_tokens = 800\n",
    )?;
    write_host_skills(codex_home.path(), &HOST_CATALOG)?;
    let (extensions, _event_rx) = catalog_extensions(
        executor_catalog(&EXECUTOR_CATALOG),
        /*include_host_provider*/ true,
    );
    let mut builder = test_codex()
        .with_home(codex_home)
        .with_extensions(extensions)
        .with_model_info_override("gpt-5.5", |model_info| {
            model_info.context_window = Some(SHORTENING_CONTEXT_WINDOW);
            model_info.max_context_window = None;
        })
        .with_config(configure_catalog_test);
    let test = builder.build_with_auto_env(&server).await?;

    test.submit_turn("Inspect the available skills.").await?;
    let request = response.single_request();
    let developer_texts = request.message_input_texts("developer");
    let host_lines = skill_lines(catalog_text(&developer_texts, "host"), "host");
    let executor_lines = skill_lines(catalog_text(&developer_texts, "exec"), "exec");
    let combined_lines = host_lines
        .iter()
        .chain(executor_lines.iter())
        .copied()
        .collect::<Vec<_>>();

    assert_full_descriptions(&host_lines, &HOST_CATALOG);
    assert_full_descriptions(&executor_lines, &EXECUTOR_CATALOG);
    assert!(metadata_cost(&combined_lines) <= 800);

    assert_catalog_model_switch(Some(800)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_keeps_full_host_only_catalog_when_it_fits() -> Result<()> {
    let (developer_texts, _) =
        rendered_catalogs(&HOST_CATALOG, &[], FULL_CATALOG_CONTEXT_WINDOW).await?;
    let host_catalog = catalog_text(&developer_texts, "host");
    let host_lines = skill_lines(host_catalog, "host");

    assert_full_descriptions(&host_lines, &HOST_CATALOG);
    assert!(host_catalog.contains("### Skill roots"));
    assert!(host_catalog.contains("(file: r0/host-alpha/SKILL.md)"));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_warns_and_omits_unreadable_host_skill() -> Result<()> {
    let server = responses::start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let codex_home = Arc::new(TempDir::new()?);
    write_host_skills(
        codex_home.path(),
        &[
            ("missing-host", "Missing host skill."),
            ("available-host", "Available host skill."),
        ],
    )?;
    let missing_skill_path =
        dunce::canonicalize(codex_home.path().join("skills/missing-host/SKILL.md"))?;
    let available_skill_path =
        dunce::canonicalize(codex_home.path().join("skills/available-host/SKILL.md"))?;
    let available_skill_contents = std::fs::read_to_string(&available_skill_path)?;
    let (extensions, _) =
        catalog_extensions(SkillCatalog::default(), /*include_host_provider*/ true);
    let mut builder = test_codex()
        .with_home(Arc::clone(&codex_home))
        .with_extensions(extensions)
        .with_config(configure_catalog_test);
    let test = builder.build_with_auto_env(&server).await?;

    std::fs::remove_file(&missing_skill_path)?;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![
            UserInput::Skill {
                name: "missing-host".to_string(),
                path: missing_skill_path.clone(),
            },
            UserInput::Skill {
                name: "available-host".to_string(),
                path: available_skill_path.clone(),
            },
        ]))
        .await?;

    let mut warnings = Vec::new();
    loop {
        match core_test_support::wait_for_event(&test.codex, |_| true).await {
            EventMsg::Warning(warning) => warnings.push(warning.message),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    let expected_warning_prefix = format!(
        "Failed to load skill missing-host at {}:",
        missing_skill_path.display()
    );
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].starts_with(&expected_warning_prefix),
        "expected unreadable skill warning, got {warnings:?}"
    );

    let skill_messages = response
        .single_request()
        .message_input_texts("user")
        .into_iter()
        .filter(|message| message.starts_with("<skill>"))
        .collect::<Vec<_>>();
    assert_eq!(
        skill_messages,
        vec![format!(
            "<skill>\n<name>available-host</name>\n<path>{}</path>\n{available_skill_contents}\n</skill>",
            available_skill_path.display()
        )]
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_keeps_full_snapshot_host_skill_prompt() -> Result<()> {
    let server = responses::start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let codex_home = Arc::new(TempDir::new()?);
    let skill_dir = codex_home.path().join("skills").join("long-host");
    std::fs::create_dir_all(&skill_dir)?;
    let prompt_tail = "full host prompt tail";
    let skill_contents = format!(
        "---\nname: long-host\ndescription: Long host skill.\n---\n\n# Long host skill\n\n{}\n{prompt_tail}\n",
        "x".repeat(8_000)
    );
    std::fs::write(skill_dir.join("SKILL.md"), &skill_contents)?;
    let (extensions, _) =
        catalog_extensions(SkillCatalog::default(), /*include_host_provider*/ true);
    let mut builder = test_codex()
        .with_home(Arc::clone(&codex_home))
        .with_extensions(extensions)
        .with_config(|config| {
            configure_catalog_test(config);
            config
                .features
                .enable(Feature::SkipHostSkillDiscovery)
                .expect("host skill provider must override the discovery opt-out");
        });
    let test = builder.build_with_auto_env(&server).await?;

    test.submit_turn("Use $long-host.").await?;
    let user_text = response
        .single_request()
        .message_input_texts("user")
        .join("\n");

    assert!(user_text.contains(&skill_contents));
    assert_eq!(
        user_text.matches("<skill>\n<name>long-host</name>").count(),
        1
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_keeps_core_host_injection_when_catalog_listings_are_disabled() -> Result<()>
{
    let server = responses::start_mock_server().await;
    let response = mount_sse_once(
        &server,
        sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
    )
    .await;
    let codex_home = Arc::new(TempDir::new()?);
    let skill_dir = codex_home.path().join("skills").join("long-host");
    std::fs::create_dir_all(&skill_dir)?;
    let prompt_tail = "full host prompt tail";
    let skill_contents = format!(
        "---\nname: long-host\ndescription: Long host skill.\n---\n\n# Long host skill\n\n{}\n{prompt_tail}\n",
        "x".repeat(8_000)
    );
    std::fs::write(skill_dir.join("SKILL.md"), &skill_contents)?;
    let (extensions, _) =
        catalog_extensions(SkillCatalog::default(), /*include_host_provider*/ true);
    let mut builder = test_codex()
        .with_home(Arc::clone(&codex_home))
        .with_extensions(extensions)
        .with_config(configure_catalog_test)
        .with_config(|config| {
            config.include_skill_instructions = false;
        });
    let test = builder.build_with_auto_env(&server).await?;

    test.submit_turn("Use $long-host.").await?;
    let user_text = response
        .single_request()
        .message_input_texts("user")
        .join("\n");

    assert!(user_text.contains(&skill_contents));
    assert_eq!(
        user_text.matches("<skill>\n<name>long-host</name>").count(),
        1
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_keeps_full_executor_only_catalog_when_it_fits() -> Result<()> {
    let (developer_texts, _) =
        rendered_catalogs(&[], &EXECUTOR_CATALOG, FULL_CATALOG_CONTEXT_WINDOW).await?;
    let executor_lines = skill_lines(catalog_text(&developer_texts, "exec"), "exec");

    assert_full_descriptions(&executor_lines, &EXECUTOR_CATALOG);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_keeps_full_host_and_executor_catalogs_when_they_fit() -> Result<()> {
    let (developer_texts, _) = rendered_catalogs(
        &HOST_CATALOG,
        &EXECUTOR_CATALOG,
        FULL_CATALOG_CONTEXT_WINDOW,
    )
    .await?;
    let host_lines = skill_lines(catalog_text(&developer_texts, "host"), "host");
    let executor_lines = skill_lines(catalog_text(&developer_texts, "exec"), "exec");

    assert_full_descriptions(&host_lines, &HOST_CATALOG);
    assert_full_descriptions(&executor_lines, &EXECUTOR_CATALOG);

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_omits_host_skills_under_extreme_host_only_pressure() -> Result<()> {
    let (developer_texts, warning_messages) =
        rendered_catalogs(&HOST_CATALOG, &[], HOST_OMITTING_CONTEXT_WINDOW).await?;
    let host_lines = skill_lines(catalog_text(&developer_texts, "host"), "host");

    assert_eq!(
        skill_names(&host_lines),
        vec!["host-alpha", "host-beta", "host-delta"]
    );
    let expected_warning = "Exceeded skills context budget. All skill descriptions were removed and 1 additional skill was not included in the model-visible skills list.";
    assert_eq!(
        warning_messages
            .iter()
            .filter(|message| message.as_str() == expected_warning)
            .count(),
        1
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_preserves_empty_core_compatible_host_fragment() -> Result<()> {
    let host_skills = [(
        "host-a-b-c-d-e-f-g-h-i-j-k-l-m-n-o-p-q-r-s-t-u-v-w-x-y-z-a-b",
        "Host-only skill.",
    )];
    let (developer_texts, warning_messages) =
        rendered_catalogs(&host_skills, &[], /*context_window*/ 1_000).await?;
    let host_fragment = developer_texts
        .iter()
        .find(|text| text.contains("## Skills"))
        .unwrap_or_else(|| {
            panic!(
                "production request should preserve the empty host skills fragment, got {developer_texts:?}"
            )
        });

    assert!(!host_fragment.contains(&format!("- {}:", host_skills[0].0)));
    assert!(!host_fragment.contains("## Host skills update"));
    assert_eq!(
        warning_messages,
        vec![
            "Exceeded skills context budget. All skill descriptions were removed and 1 additional skill was not included in the model-visible skills list."
                .to_string()
        ]
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn successive_turns_do_not_repeat_unchanged_host_budget_warning() -> Result<()> {
    let (_, warning_messages) = rendered_catalogs_for_turns(
        &HOST_CATALOG,
        &[],
        HOST_OMITTING_CONTEXT_WINDOW,
        /*turn_count*/ 2,
    )
    .await?;
    let expected_warning = "Exceeded skills context budget. All skill descriptions were removed and 1 additional skill was not included in the model-visible skills list.";

    assert_eq!(
        warning_messages
            .iter()
            .filter(|message| message.as_str() == expected_warning)
            .count(),
        1
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_omits_executor_skills_under_extreme_executor_only_pressure() -> Result<()>
{
    let (developer_texts, _) =
        rendered_catalogs(&[], &EXECUTOR_CATALOG, EXECUTOR_OMITTING_CONTEXT_WINDOW).await?;
    let executor_text = executor_omission_text(&developer_texts);
    let executor_lines = skill_lines(executor_text, "exec");

    assert_eq!(skill_names(&executor_lines), vec!["exec-alpha"]);
    assert!(executor_text.contains("- 5 additional skills omitted from this bounded skills list."));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_omits_executor_skills_after_host_skills_under_extreme_pressure()
-> Result<()> {
    let (developer_texts, _) = rendered_catalogs(
        &HOST_CATALOG,
        &EXECUTOR_CATALOG,
        MIXED_EXECUTOR_OMITTING_CONTEXT_WINDOW,
    )
    .await?;
    let host_lines = developer_texts
        .iter()
        .flat_map(|text| skill_lines(text, "host"))
        .collect::<Vec<_>>();
    let executor_text = executor_omission_text(&developer_texts);
    let executor_lines = skill_lines(executor_text, "exec");

    assert_eq!(skill_names(&host_lines), Vec::<&str>::new());
    assert_eq!(skill_names(&executor_lines), vec!["exec-alpha"]);
    assert!(executor_text.contains("- 5 additional skills omitted from this bounded skills list."));
    assert!(developer_texts.iter().any(|text| text.contains(
        "Host skills are available but omitted from the model-visible skills list because the skills context budget was exceeded."
    )));

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_turn_omits_host_skills_before_executor_skills_under_extreme_mixed_pressure()
-> Result<()> {
    let (developer_texts, warning_messages) = rendered_catalogs(
        &HOST_CATALOG,
        &EXECUTOR_CATALOG,
        MIXED_HOST_OMITTING_CONTEXT_WINDOW,
    )
    .await?;
    let host_lines = skill_lines(catalog_text(&developer_texts, "host"), "host");
    let executor_lines = skill_lines(catalog_text(&developer_texts, "exec"), "exec");

    assert_eq!(
        skill_names(&host_lines),
        vec!["host-alpha", "host-beta", "host-delta"]
    );
    assert_eq!(
        skill_names(&executor_lines),
        EXECUTOR_CATALOG
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
    );
    assert!(warning_messages.contains(
        &"Exceeded skills context budget. All skill descriptions were removed and 1 additional skill was not included in the model-visible skills list."
            .to_string()
    ));

    Ok(())
}
