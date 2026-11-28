//! Host budgets and agent session reads use World State.

use super::*;
use codex_extension_api::ContextContributor;
use codex_extension_api::ExtensionFuture;
use codex_extension_api::PreviousWorldStateSection;
use codex_extension_api::RenderedWorldStateFragment;
use codex_extension_api::WorldStateContributionInput;
use codex_extension_api::WorldStateSectionContribution;
use codex_extension_api::input_text;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

struct HostBudgetContext {
    remaining: Arc<AtomicI64>,
}

impl ContextContributor for HostBudgetContext {
    fn contribute_world_state<'a>(
        &'a self,
        _input: WorldStateContributionInput<'a>,
    ) -> ExtensionFuture<'a, Vec<WorldStateSectionContribution>> {
        let remaining = self.remaining.load(Ordering::SeqCst);
        let threshold = [750, 400, 100]
            .into_iter()
            .filter(|threshold| remaining <= *threshold)
            .count();
        Box::pin(async move {
            vec![
                WorldStateSectionContribution::new("host_budget_reminder", move |previous| {
                    if let PreviousWorldStateSection::Known(previous) = previous
                        && previous.as_u64().is_some_and(|index| index >= threshold as u64)
                    {
                        return (None, None);
                    }
                    (
                        Some(json!(threshold)),
                        Some(RenderedWorldStateFragment::new(
                            "developer",
                            ("<rollout_budget>\n", "\n</rollout_budget>"),
                            input_text(format!(
                                "You have {remaining} weighted tokens left in the shared session token budget."
                            )),
                        )),
                    )
                })
                .with_retained_fragment_matcher(|role, text| {
                    role == "developer" && text.contains("<rollout_budget>")
                })
                .without_full_context(),
            ]
        })
    }
}

// At 400 the cutoff section opts out. At 350 and 325 the install section opts out.
// Both later values share a comparison bucket, so rendering 325 proves the markers were cleared.
pub(super) struct PrefixBudgetReminders {
    pub(super) remaining: AtomicI64,
}

impl ContextContributor for PrefixBudgetReminders {
    fn contribute_world_state<'a>(
        &'a self,
        _input: WorldStateContributionInput<'a>,
    ) -> ExtensionFuture<'a, Vec<WorldStateSectionContribution>> {
        let remaining = self.remaining.load(Ordering::SeqCst);
        let section = move |id: &'static str| {
            WorldStateSectionContribution::new(id, move |previous| {
                let threshold = json!(remaining / 100);
                if matches!(previous, PreviousWorldStateSection::Known(value) if value == &threshold)
                {
                    return (None, None);
                }
                (
                    Some(threshold),
                    Some(RenderedWorldStateFragment::new(
                        "developer",
                        ("", ""),
                        input_text(format!("{id}: {remaining} tokens remain.")),
                    )),
                )
            })
        };
        Box::pin(async move {
            let cutoff = section("cutoff_budget");
            let install = section("install_budget");
            if remaining == 400 {
                vec![cutoff.without_full_context(), install]
            } else {
                vec![cutoff, install.without_full_context()]
            }
        })
    }
}
