//! Exercises managed provider routing and conflict diagnostics through real turns.

use anyhow::Result;
use codex_config::LoaderOverrides;
use codex_config::config_toml::ConfigToml;
use codex_config::test_support::CloudConfigBundleFixture;
use codex_core::config::ConfigBuilder;
use pretty_assertions::assert_eq;
use tempfile::tempdir;

#[tokio::test]
async fn cloud_provider_auth_merges_before_parsing_and_resolves_cwd_from_codex_home() -> Result<()>
{
    let home = tempdir()?;
    std::fs::write(
        home.path().join("config.toml"),
        "[model_providers.gateway]\nname = 'Local'\nexperimental_bearer_token = 'local-token'",
    )?;
    // Cloud requirements arrive highest-priority first.
    let managed = CloudConfigBundleFixture::enterprise_requirement(
        "[model_providers.gateway.auth]\ntimeout_ms = 10000\ncwd = 'auth'",
    )
    .add_enterprise_requirement(
        r#"
model_provider = "gateway"
[model_providers.gateway]
name = "Managed gateway"
base_url = "https://gateway.example/v1"
[model_providers.gateway.auth]
command = "get-token"
args = ["--token"]
refresh_interval_ms = 12345
"#,
    )
    .into_loader();
    let config = ConfigBuilder::default()
        .codex_home(home.path().to_path_buf())
        .loader_overrides(LoaderOverrides::without_managed_config_for_tests())
        .cloud_config_bundle(managed)
        .build()
        .await?;
    let cwd = toml::Value::String(home.path().join("auth").display().to_string());
    let expected: ConfigToml = toml::from_str(&format!(
        r#"
[model_providers.gateway]
name = "Managed gateway"
base_url = "https://gateway.example/v1"
[model_providers.gateway.auth]
command = "get-token"
args = ["--token"]
timeout_ms = 10000
refresh_interval_ms = 12345
cwd = {cwd}
"#
    ))?;
    assert_eq!(config.model_provider, expected.model_providers["gateway"]);
    Ok(())
}
