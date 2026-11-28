//! Verifies metadata-only V2 skill projection and refresh without legacy discovery.

use super::*;
use codex_exec_server::DiscoverV2CapabilitiesResponse;
use codex_exec_server::DiscoveredPluginFiles;
use codex_exec_server::ExecutorCapabilityDiscoveryV2Snapshot;
use codex_exec_server::ExecutorPlugin;
use codex_exec_server::ExecutorSkill;
use codex_skills_extension::ExecutorSkillProvider;
use pretty_assertions::assert_eq;

fn installation(
    environment_id: &str,
) -> Result<ExecutorCapabilityDiscoveryV2Snapshot, Box<dyn std::error::Error>> {
    Ok(ExecutorCapabilityDiscoveryV2Snapshot {
        environment_id: environment_id.to_string(),
        result: Ok(Arc::new(DiscoverV2CapabilitiesResponse {
            plugins: vec![ExecutorPlugin {
                id: "local-name@marketplace".to_string(),
                display_name: "Local plugin".to_string(),
                remote_plugin_id: Some("Plugin_123".to_string()),
                version: "1".to_string(),
                root: PathUri::parse("file:///plugins/local-name/1")?,
                files: DiscoveredPluginFiles {
                    manifest: codex_exec_server::CapabilityTextFile {
                        path: PathUri::parse(
                            "file:///plugins/local-name/1/.codex-plugin/plugin.json",
                        )?,
                        contents: r#"{"name":"local-name"}"#.to_string(),
                    },
                    mcp_config: None,
                    apps_config: None,
                },
                skills: vec![ExecutorSkill {
                    name: "local-name:work".to_string(),
                    description: "Environment description".to_string(),
                    short_description: None,
                    path: PathUri::parse(
                        "file:///plugins/local-name/1/skills/other-directory/SKILL.md",
                    )?,
                    discovery_root: None,
                    dependencies: None,
                    policy: None,
                }],
            }],
            ..Default::default()
        })),
    })
}

#[tokio::test]
async fn v2_empty_failed_and_partial_results_never_load_legacy_roots() -> TestResult {
    let provider =
        ExecutorSkillProvider::new_with_restriction_product(/*restriction_product*/ None);
    let successful = installation("executor-a")?;
    let failed = ExecutorCapabilityDiscoveryV2Snapshot {
        environment_id: "executor-b".to_string(),
        result: Err("discovery unavailable".to_string()),
    };
    let root = SelectedCapabilityRoot {
        id: "legacy".to_string(),
        location: CapabilityRootLocation::Environment {
            environment_id: "unavailable-legacy-executor".to_string(),
            path: PathUri::parse("file:///legacy").unwrap(),
        },
    };
    let access = FileSystemEnvironmentAccessor::unrestricted(&LOCAL_FS);
    let query = |snapshots| SkillListQuery {
        turn_id: Some("turn-1".to_string()),
        // V2 must ignore this unavailable legacy root.
        executor_roots: vec![AccessedSelectedCapabilityRoot {
            root: &root,
            fs: &access,
        }],
        host_snapshot: None,
        include_host_skills: false,
        include_bundled_skills: false,
        include_cloud_skills: false,
        mcp_resources: None,
        executor_capability_discovery: None,
        executor_capability_discovery_v2: Some(snapshots),
    };
    let successful_catalog = provider.list(query(vec![successful.clone()])).await?;
    let failure_warning =
        "Environment `executor-b` discovery failed: discovery unavailable".to_string();
    for (snapshots, expected) in [
        (Vec::new(), SkillCatalog::default()),
        (
            vec![failed.clone()],
            SkillCatalog {
                is_partial: true,
                entries: Vec::new(),
                warnings: vec![failure_warning.clone()],
            },
        ),
        (
            vec![successful, failed],
            SkillCatalog {
                is_partial: true,
                warnings: vec![failure_warning],
                ..successful_catalog
            },
        ),
    ] {
        assert_eq!(provider.list(query(snapshots)).await?, expected);
    }
    Ok(())
}
