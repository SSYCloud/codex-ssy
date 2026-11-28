//! Covers metadata parity and inventory discovery independent of plugin enablement.

use pretty_assertions::assert_eq;

use crate::DiscoverV2CapabilitiesRequest;
use crate::ExecutorSkill;
use crate::LocalFileSystem;
use crate::SkillDiscoveryRoot;
use crate::discover_v2::capability_locations::tests::request;
use crate::discover_v2::capability_locations::tests::write;
use crate::discover_v2::capability_manager::CapabilityManager;
use codex_utils_path_uri::PathUri;

const SKILL: &str =
    "---\nname: deploy\ndescription: Deploy the service.\n---\nPRIVATE_INSTRUCTION_BODY_SENTINEL\n";

fn expected_skill(path: PathUri, name: &str) -> ExecutorSkill {
    ExecutorSkill {
        name: name.to_string(),
        description: "Deploy the service.".to_string(),
        short_description: None,
        path,
        discovery_root: None,
        dependencies: None,
        policy: None,
    }
}

#[tokio::test]
async fn discovery_reports_location_failures_without_paths() -> anyhow::Result<()> {
    use codex_protocol::models::PermissionProfile;
    use codex_protocol::permissions::FileSystemSandboxPolicy;
    use codex_protocol::permissions::NetworkSandboxPolicy;

    let temp = tempfile::tempdir()?;
    request(temp.path())?;
    let locations = crate::discover_v2::capability_locations::CapabilityLocations {
        warnings: vec!["could not scan plugin cache /private/plugins/cache".into()],
        ..Default::default()
    };
    let sandbox = crate::FileSystemSandboxContext::from_permission_profile(
        PermissionProfile::from_runtime_permissions(
            &FileSystemSandboxPolicy::restricted(Vec::new()),
            NetworkSandboxPolicy::Restricted,
        ),
        PathUri::from_host_native_path(temp.path().join("project"))?,
    );
    for sandbox in [None, Some(&sandbox)] {
        let response = super::load_capability_discoveries(
            &LocalFileSystem::unsandboxed(),
            &locations,
            sandbox,
        )
        .await?;
        assert_eq!(
            *response,
            crate::DiscoverV2CapabilitiesResponse {
                warnings: vec![
                    "some capability locations could not be resolved; discovery may be incomplete"
                        .into(),
                ],
                ..Default::default()
            }
        );
    }
    Ok(())
}

#[tokio::test]
async fn standalone_skills_retain_their_search_roots() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let request = request(temp.path())?;
    let roots = [
        ("codex-home-skills", "codex/skills"),
        ("user-agent-skills", "home/.agents/skills"),
        ("system-skills", "etc/codex/skills"),
    ];
    let mut expected = Vec::new();
    for (id, root) in roots {
        for relative in ["deploy/SKILL.md", "nested/deploy/SKILL.md"] {
            let path = format!("{root}/{relative}");
            write(temp.path(), &path, SKILL)?;
            let mut skill = expected_skill(
                PathUri::from_host_native_path(temp.path().join(path))?,
                "deploy",
            );
            skill.discovery_root = Some(SkillDiscoveryRoot {
                id: id.to_string(),
                path: PathUri::from_host_native_path(temp.path().join(root))?,
            });
            expected.push(skill);
        }
    }
    let manager = CapabilityManager::new(LocalFileSystem::unsandboxed());
    manager.seed_prewarmed_locations(request.clone()).await?;
    let query = DiscoverV2CapabilitiesRequest {
        force_reload: false,
        cwd: PathUri::from_host_native_path(temp.path().join("project"))?,
        sandbox: None,
    };
    let response = manager.get_or_refresh_discovery(query.clone()).await?;
    assert_eq!(response.skills, expected);
    // Cached discovery must retain the same root metadata.
    assert_eq!(manager.get_or_refresh_discovery(query).await?, response);
    Ok(())
}
