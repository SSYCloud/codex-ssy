use std::path::Path;

use anyhow::Result;
use app_test_support::TestAppServer;
use app_test_support::to_response;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::UserInput;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_rollout::RolloutItem;
use serde::de::DeserializeOwned;
use tokio::time::Duration;
use tokio::time::timeout;

// macOS and Windows Bazel CI can spend tens of seconds starting app-server
// subprocesses or processing test RPCs under load.
#[cfg(any(target_os = "macos", windows))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(not(any(target_os = "macos", windows)))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(10);
const COMMIT_ATTRIBUTION: &str = "Co-authored-by: Codex <noreply@openai.com>";
const PR_ATTRIBUTION: &str = "Generated with [Codex](https://openai.com/codex/).";
const ATTRIBUTION_DISABLED: &str = "attribution is disabled for the current workspace";
const LEGACY_COMMIT_ATTRIBUTION_INSTRUCTIONS: &str = "\
When you write or edit a git commit message, ensure the message ends with this trailer exactly once:
Co-authored-by: Codex <noreply@openai.com>

Rules:
- Keep existing trailers and append this trailer at the end if missing.
- Do not duplicate this trailer if it already exists.
- Keep one blank line between the commit body and trailer block.";

#[derive(Clone, Copy)]
enum LegacyAttribution {
    CommitOnly,
    UnlinkedPullRequest,
}

fn replace_attribution_fragment_with_legacy(
    rollout_path: &Path,
    legacy_attribution: LegacyAttribution,
) -> Result<()> {
    let rollout = std::fs::read_to_string(rollout_path)?;
    let mut replaced = false;
    let mut removed_saved_attribution = false;
    let lines = rollout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut line = codex_rollout::parse_rollout_line(line)?;
            if let RolloutItem::ResponseItem(response_item) = &mut line.item
                && let ResponseItem::Message { role, content, .. } = &mut response_item.item
                && role == "developer"
            {
                for item in content {
                    if let ContentItem::InputText { text } = item
                        && text.contains("<git_attribution>")
                    {
                        *text = match legacy_attribution {
                            LegacyAttribution::CommitOnly => {
                                LEGACY_COMMIT_ATTRIBUTION_INSTRUCTIONS.to_string()
                            }
                            LegacyAttribution::UnlinkedPullRequest => {
                                text.replace(PR_ATTRIBUTION, "Generated with Codex.")
                            }
                        };
                        replaced = true;
                    }
                }
            }
            if let RolloutItem::WorldState(world_state) = &mut line.item
                && world_state.state.remove("git_attribution").is_some()
            {
                removed_saved_attribution = true;
            }
            serde_json::to_string(&line)
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    anyhow::ensure!(replaced, "rollout did not contain git attribution context");
    anyhow::ensure!(
        removed_saved_attribution,
        "rollout did not contain saved git attribution state"
    );
    std::fs::write(rollout_path, format!("{}\n", lines.join("\n")))?;
    Ok(())
}

async fn read_response<T: DeserializeOwned>(
    app_server: &mut TestAppServer,
    request_id: i64,
) -> Result<T> {
    let response = timeout(
        DEFAULT_READ_TIMEOUT,
        app_server.read_stream_until_response_message(RequestId::Integer(request_id)),
    )
    .await??;
    to_response(response)
}

async fn run_turn(app_server: &mut TestAppServer, thread_id: &str, text: &str) -> Result<()> {
    timeout(
        DEFAULT_READ_TIMEOUT,
        app_server.start_turn_and_wait_for_completion(TurnStartParams {
            thread_id: thread_id.to_string(),
            input: vec![UserInput::Text {
                text: text.to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        }),
    )
    .await??;
    Ok(())
}
