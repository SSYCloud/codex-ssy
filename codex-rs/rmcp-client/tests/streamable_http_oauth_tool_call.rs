//! Exercises OAuth recovery through a real MCP client, with isolated file credentials.

mod streamable_http_test_support;


use tempfile::TempDir;
use tokio::process::Command;


const SERVER_NAME: &str = "runtime-oauth";
const SCENARIO_ENV: &str = "MCP_TEST_RUNTIME_OAUTH_SCENARIO";

#[tokio::test]
async fn runtime_oauth_recovery() -> anyhow::Result<()> {
    run_scenarios(&[
        "no-refresh",
        "rejected",
        "malformed",
        "transient",
        "early-malformed",
        "early-transient",
        "refreshable",
        "unexpired",
        "unknown-expiry",
        "revoked",
    ])
    .await
}

#[tokio::test]
async fn startup_oauth_recovery() -> anyhow::Result<()> {
    run_scenarios(&[
        "startup-malformed",
        "startup-transient",
        "startup-refreshable",
    ])
    .await
}

async fn run_scenarios(scenarios: &[&str]) -> anyhow::Result<()> {
    for scenario in scenarios {
        let home = TempDir::new()?;
        let output = Command::new(std::env::current_exe()?)
            .args(["runtime_oauth_child", "--exact", "--ignored", "--nocapture"])
            .env("CODEX_HOME", home.path())
            .env(SCENARIO_ENV, scenario)
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{scenario}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}
