use super::*;
use crate::config::PermissionProfileState;
use crate::session::session::SessionConfiguration;
use crate::session::session::SessionSettingsUpdate;
use crate::session::tests::make_session_configuration_for_tests;
use codex_config::ConfigLayerStack;
use codex_config::RequirementSource;
use codex_config::Sourced;
use codex_features::Feature;
use codex_protocol::RequestCountry;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::models::PermissionProfile;
use pretty_assertions::assert_eq;
use std::collections::BTreeSet;
use std::sync::Arc;

pub(crate) fn update_selected_settings_for_test(
    settings: &mut ResolvedStepSettings,
    update: impl FnOnce(&mut StepSettings),
) {
    update(Arc::make_mut(&mut settings.selected));
}

fn set_requirements(configuration: &mut SessionConfiguration, requirements: ConfigRequirements) {
    let config = Arc::make_mut(&mut configuration.original_config_do_not_use);
    config.config_layer_stack = ConfigLayerStack::new(
        config
            .config_layer_stack
            .all_layers_low_to_high()
            .cloned()
            .collect(),
        requirements,
        config.config_layer_stack.requirements_toml().clone(),
    )
    .expect("replace test requirements");
}

#[tokio::test]
async fn proposed_permission_profile_is_checked_before_step_settings() {
    let mut configuration = make_session_configuration_for_tests().await;
    let permission = Constrained::allow_only(PermissionProfile::read_only());
    let permission_error = permission
        .can_set(&PermissionProfile::Disabled)
        .unwrap_err();
    configuration.permission_profile_state =
        PermissionProfileState::from_constrained_legacy(permission).unwrap();
    let approval = Constrained::allow_only(AskForApproval::OnRequest);
    let approval_error = approval.can_set(&AskForApproval::Never).unwrap_err();
    Arc::make_mut(&mut configuration.step_settings).approval_policy = approval;
    let mut requirements = configuration
        .original_config_do_not_use
        .config_layer_stack
        .requirements()
        .clone();
    requirements.approvals_reviewer.value = Constrained::allow_only(ApprovalsReviewer::User);
    let reviewer_error = requirements
        .approvals_reviewer
        .can_set(&ApprovalsReviewer::AutoReview)
        .unwrap_err();
    requirements.auto_review_required_models = Some(Sourced::new(
        BTreeSet::from(["protected-model".to_string()]),
        RequirementSource::Unknown,
    ));
    set_requirements(&mut configuration, requirements);
    let protected_mode = configuration.step_settings.collaboration_mode.with_updates(
        Some("protected-model".to_string()),
        /*effort*/ None,
        /*developer_instructions*/ None,
    );

    let invalid_profile = SessionSettingsUpdate {
        permission_profile: Some(PermissionProfile::Disabled),
        ..Default::default()
    };
    assert_eq!(
        configuration.apply(&invalid_profile, &[]).err().as_ref(),
        Some(&permission_error)
    );
    for (step_settings, expected) in [
        (
            StepSettingsUpdate {
                approval_policy: Some(AskForApproval::Never),
                ..Default::default()
            },
            &approval_error,
        ),
        (
            StepSettingsUpdate {
                approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
                ..Default::default()
            },
            &reviewer_error,
        ),
        (
            StepSettingsUpdate {
                collaboration_mode: Some(protected_mode),
                ..Default::default()
            },
            &reviewer_error,
        ),
    ] {
        assert_eq!(
            configuration
                .step_settings
                .apply(
                    &step_settings,
                    &configuration.step_settings_constraints(&[]),
                )
                .err()
                .as_ref(),
            Some(expected),
        );
        assert_eq!(
            configuration
                .apply(
                    &SessionSettingsUpdate {
                        step_settings,
                        ..invalid_profile.clone()
                    },
                    &[]
                )
                .err()
                .as_ref(),
            Some(&permission_error),
        );
    }
}

#[tokio::test]
async fn model_review_requirement_uses_the_proposed_permission_profile() {
    let mut configuration = make_session_configuration_for_tests().await;
    configuration.permission_profile_state = PermissionProfileState::from_constrained_legacy(
        Constrained::allow_any(PermissionProfile::Disabled),
    )
    .unwrap();
    Arc::make_mut(&mut configuration.step_settings).approvals_reviewer = ApprovalsReviewer::User;
    Arc::make_mut(&mut configuration.original_config_do_not_use)
        .features
        .enable(Feature::GuardianApproval)
        .unwrap();
    let mut requirements = configuration
        .original_config_do_not_use
        .config_layer_stack
        .requirements()
        .clone();
    requirements.auto_review_required_models = Some(Sourced::new(
        BTreeSet::from(["protected-model".to_string()]),
        RequirementSource::Unknown,
    ));
    set_requirements(&mut configuration, requirements);
    let collaboration_mode = configuration.step_settings.collaboration_mode.with_updates(
        Some("protected-model".to_string()),
        /*effort*/ None,
        /*developer_instructions*/ None,
    );
    let updates = SessionSettingsUpdate {
        step_settings: StepSettingsUpdate {
            collaboration_mode: Some(collaboration_mode.clone()),
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(
        configuration.apply(&updates, &[]).err(),
        Some(ConstraintError::AutoReviewRequired {
            model: "protected-model".to_string()
        }),
    );
    let updated = configuration
        .apply(
            &SessionSettingsUpdate {
                permission_profile: Some(PermissionProfile::read_only()),
                ..updates
            },
            &[],
        )
        .expect("the proposed restricted profile permits the protected model");
    assert_eq!(
        updated.step_settings.as_ref(),
        &StepSettings {
            collaboration_mode,
            approvals_reviewer: ApprovalsReviewer::AutoReview,
            ..configuration.step_settings.as_ref().clone()
        }
    );
    assert_eq!(updated.permission_profile(), PermissionProfile::read_only());
    assert_eq!(
        updated
            .apply(
                &SessionSettingsUpdate {
                    permission_profile: Some(PermissionProfile::Disabled),
                    ..Default::default()
                },
                &[],
            )
            .err(),
        Some(ConstraintError::AutoReviewRequired {
            model: "protected-model".to_string(),
        }),
    );
}

fn configured_settings() -> StepSettings {
    StepSettings {
        request_country: RequestCountry::from_iso_code("DE").unwrap(),
        collaboration_mode: CollaborationMode {
            mode: ModeKind::Default,
            settings: Settings {
                model: "model-a".to_string(),
                reasoning_effort: Some(ReasoningEffort::Low),
                developer_instructions: Some("keep these instructions".to_string()),
            },
        },
        reasoning_summary: Some(ReasoningSummary::Concise),
        service_tier: None,
        personality: Some(Personality::Friendly),
        approval_policy: Constrained::allow_any(AskForApproval::OnRequest),
        approvals_reviewer: ApprovalsReviewer::User,
    }
}

fn step_settings_constraints(requirements: &ConfigRequirements) -> StepSettingsConstraints<'_> {
    StepSettingsConstraints {
        requirements,
        guardian_approval_enabled: false,
        trusted_guardian_reviewer: false,
        has_full_disk_write_access: false,
    }
}

#[test]
fn sparse_patch_uses_the_settings_version_being_updated() {
    let requirements = ConfigRequirements::default();
    let constraints = step_settings_constraints(&requirements);
    let initial = configured_settings();
    let tier_update = StepSettingsUpdate {
        request_country: Some(RequestCountry::from_iso_code("US").unwrap()),
        service_tier: Some(Some("fast".to_string())),
        ..Default::default()
    };
    let latest = initial
        .apply(
            &StepSettingsUpdate {
                model: Some("model-b".to_string()),
                effort: Some(Some(ReasoningEffort::High)),
                ..Default::default()
            },
            &constraints,
        )
        .expect("model update should apply");

    let updated = latest
        .apply(&tier_update, &constraints)
        .expect("a previously prepared sparse update should apply");
    let expected = StepSettings {
        request_country: RequestCountry::from_iso_code("US").unwrap(),
        service_tier: Some(ServiceTier::Fast.request_value().to_string()),
        ..latest
    };
    assert_eq!(updated, expected);
}

#[test]
fn collaboration_replacement_wins_and_effort_clear_remains_sparse() {
    let requirements = ConfigRequirements::default();
    let constraints = step_settings_constraints(&requirements);
    let initial = configured_settings();
    let replacement = CollaborationMode {
        mode: ModeKind::Plan,
        settings: Settings {
            model: "model-b".to_string(),
            reasoning_effort: Some(ReasoningEffort::Medium),
            developer_instructions: None,
        },
    };
    let replaced = initial
        .apply(
            &StepSettingsUpdate {
                model: Some("ignored-model".to_string()),
                effort: Some(Some(ReasoningEffort::High)),
                collaboration_mode: Some(replacement.clone()),
                ..Default::default()
            },
            &constraints,
        )
        .expect("collaboration mode should replace model and effort edits");
    assert_eq!(
        replaced,
        StepSettings {
            collaboration_mode: replacement.clone(),
            ..initial
        }
    );

    let cleared = replaced
        .apply(
            &StepSettingsUpdate {
                effort: Some(None),
                request_country: Some(RequestCountry::UNKNOWN),
                ..Default::default()
            },
            &constraints,
        )
        .expect("effort clear should apply");
    assert_eq!(
        cleared,
        StepSettings {
            request_country: RequestCountry::UNKNOWN,
            collaboration_mode: replacement.with_updates(
                /*model*/ None,
                Some(None),
                /*developer_instructions*/ None,
            ),
            ..replaced
        }
    );
}
