//! Snapshots skill deduplication and incremental catalogs across turns and context resets.

use anyhow::Result;
use core_test_support::context_snapshot;
use core_test_support::context_snapshot::ContextSnapshotOptions;
use core_test_support::responses;
use pretty_assertions::assert_eq;

use super::super::skills_extension::RepositoryGrant;
use super::super::skills_extension::repository_skill_grant_history;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repository_skill_turn_grant() -> Result<()> {
    let Some((requests, skill_root)) =
        repository_skill_grant_history(RepositoryGrant::Turn).await?
    else {
        return Ok(());
    };
    let withdrawn = requests
        .iter()
        .map(|request| {
            request
                .message_input_texts("developer")
                .iter()
                .any(|text| text.contains("Some previously listed skills are no longer available."))
        })
        .collect::<Vec<_>>();
    assert_eq!(withdrawn, [false, false, true, true]);
    assert!(
        requests[3]
            .message_input_texts("developer")
            .iter()
            .any(|text| {
                text.contains("Some previously unavailable skills are available again.")
            })
    );
    // Normalize the executor's temporary path before long tool arguments are clipped and hashed.
    let skill_root = serde_json::to_string(&skill_root.inferred_native_path_string())?;
    let mut bodies = requests
        .iter()
        .map(responses::ResponsesRequest::body_json)
        .collect::<Vec<_>>();
    for body in &mut bodies {
        for item in body["input"].as_array_mut().expect("request input") {
            for field in ["arguments", "output"] {
                if let Some(serde_json::Value::String(text)) = item.get_mut(field) {
                    *text = text.replace(&skill_root, r#""<CWD>/.agents/skills""#);
                }
            }
        }
    }
    insta::assert_snapshot!(
        "repository_skill_turn_grant",
        context_snapshot::format_context_snapshot(
            "A repository skill appears after approval. The next turn withdraws it, then restores it after reapproval.",
            &bodies
                .iter()
                .map(context_snapshot::SnapshotEntry::body)
                .collect::<Vec<_>>(),
            &ContextSnapshotOptions::default().include_request_settings(),
        )
    );
    Ok(())
}
