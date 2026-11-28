//! Checks reconstructed history against live compaction and persisted replacement items.
#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn reconstruct_history_matches_live_compactions() {
    let (session, turn_context) = make_session_and_context().await;
    let (rollout_items, expected) = sample_rollout(&session, &turn_context).await;

    let reconstruction_turn = session.new_default_turn().await;
    let reconstructed = session
        .reconstruct_history_from_rollout(reconstruction_turn.as_ref(), &rollout_items)
        .await;

    assert_eq!(expected, raw_envelopes(&reconstructed.history));
    assert_eq!(2, reconstructed.window_number);
    assert_eq!(
        reconstructed
            .window_id
            .map(|window_id| Uuid::parse_str(&window_id.to_string())
                .unwrap()
                .get_version_num()),
        Some(7)
    );
}
