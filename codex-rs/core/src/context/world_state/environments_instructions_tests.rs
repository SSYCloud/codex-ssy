use super::*;
use crate::context::ContextualUserFragment;
use codex_protocol::models::ResponseItem;
use pretty_assertions::assert_eq;

#[test]
fn legacy_guidance_is_not_injected_again() {
    let mut world_state = super::super::WorldState::default();
    world_state.add_section(EnvironmentsInstructionsState::new(/*enabled*/ true));
    let legacy: ResponseItem = ContextualUserFragment::into(EnvironmentsInstructions);

    assert!(
        world_state
            .render_history_fragment_diff(/*previous*/ None, &[legacy])
            .1
            .is_empty()
    );
}

#[test]
fn persisted_guidance_is_restored_only_when_missing_from_history() {
    let mut world_state = super::super::WorldState::default();
    world_state.add_section(EnvironmentsInstructionsState::new(/*enabled*/ true));
    let snapshot = world_state.render_full().0;
    let retained: ResponseItem = ContextualUserFragment::into(EnvironmentsInstructions);

    assert_eq!(
        world_state
            .render_history_fragment_diff(Some(&snapshot), &[])
            .1
            .len(),
        1
    );
    assert!(
        world_state
            .render_history_fragment_diff(Some(&snapshot), &[retained])
            .1
            .is_empty()
    );
}
