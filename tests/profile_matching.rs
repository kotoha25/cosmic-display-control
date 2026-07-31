// SPDX-License-Identifier: MPL-2.0

use cosmic_display_control::domain::{DisplayConfiguration, ModeId, OutputId};
use cosmic_display_control::profile::{
    AutomationAction, MatchConfidence, ProfileAdaptation, ProfileKind, capture_profile,
    match_profile,
};
use cosmic_display_control::test_support::snapshot;

#[test]
fn identical_outputs_swapped_between_ports_follow_connection_roles() {
    let mut original = snapshot(3);
    for output in original.outputs.values_mut().skip(1) {
        output.identity.model = Some("Identical".into());
        output.identity.serial = None;
        output.identity.edid_hash = Some("same-edid".into());
    }
    let profile = capture_profile(
        1,
        "Desk",
        ProfileKind::Manual,
        &original,
        &DisplayConfiguration::from_snapshot(&original),
        AutomationAction::Ask,
    );
    let mut swapped = original.clone();
    let first_connector = swapped.outputs[&OutputId(2)].identity.connector.clone();
    let second_connector = swapped.outputs[&OutputId(3)].identity.connector.clone();
    swapped
        .outputs
        .get_mut(&OutputId(2))
        .unwrap()
        .identity
        .connector = second_connector;
    swapped
        .outputs
        .get_mut(&OutputId(2))
        .unwrap()
        .identity
        .drm_path = Some("/sys/class/drm/card0-DP-2".into());
    swapped
        .outputs
        .get_mut(&OutputId(3))
        .unwrap()
        .identity
        .connector = first_connector;
    swapped
        .outputs
        .get_mut(&OutputId(3))
        .unwrap()
        .identity
        .drm_path = Some("/sys/class/drm/card0-DP-1".into());
    let result = match_profile(&profile, &swapped);

    assert_eq!(result.confidence, MatchConfidence::Exact);
    assert_eq!(result.assignments.len(), 3);
}

#[test]
fn ambiguous_incomplete_identity_is_never_automatic() {
    let mut observed = snapshot(2);
    for output in observed.outputs.values_mut() {
        output.identity.edid_hash = None;
        output.identity.serial = None;
        output.identity.make = None;
        output.identity.model = None;
        output.identity.drm_path = None;
    }
    let profile = capture_profile(
        1,
        "Unknown",
        ProfileKind::Learned,
        &observed,
        &DisplayConfiguration::from_snapshot(&observed),
        AutomationAction::ApplyAutomatically,
    );
    for output in observed.outputs.values_mut() {
        output.identity.connector.clear();
    }

    let result = match_profile(&profile, &observed);

    assert_eq!(result.confidence, MatchConfidence::Ambiguous);
    assert!(!result.can_apply_automatically());
}

#[test]
fn missing_mode_is_replaced_without_disabling_the_display() {
    let original = snapshot(2);
    let mut configuration = DisplayConfiguration::from_snapshot(&original);
    configuration.outputs.get_mut(&OutputId(2)).unwrap().mode = Some(ModeId(2));
    let profile = capture_profile(
        1,
        "Projector",
        ProfileKind::Manual,
        &original,
        &configuration,
        AutomationAction::ApplyAutomatically,
    );
    let mut current = original.clone();
    current
        .outputs
        .get_mut(&OutputId(2))
        .unwrap()
        .modes
        .retain(|mode| mode.id != ModeId(2));

    let result = match_profile(&profile, &current);

    assert_eq!(result.confidence, MatchConfidence::Adaptable);
    assert!(result.candidate.as_ref().unwrap().outputs[&OutputId(2)].enabled);
    assert!(
        result
            .adaptations
            .iter()
            .any(|adaptation| matches!(adaptation, ProfileAdaptation::ModeChanged { .. }))
    );
    assert!(!result.can_apply_automatically());
}

#[test]
fn colliding_edid_hashes_without_connection_evidence_are_ambiguous() {
    let mut observed = snapshot(3);
    for output in observed.outputs.values_mut().skip(1) {
        output.identity.edid_hash = Some("colliding-hash".into());
        output.identity.make = Some("Same".into());
        output.identity.model = Some("Panel".into());
        output.identity.serial = None;
        output.identity.connector.clear();
        output.identity.drm_path = None;
        output.identity.dock_id = None;
    }
    let profile = capture_profile(
        1,
        "Collision",
        ProfileKind::Learned,
        &observed,
        &DisplayConfiguration::from_snapshot(&observed),
        AutomationAction::ApplyAutomatically,
    );

    let result = match_profile(&profile, &observed);

    assert_eq!(result.confidence, MatchConfidence::Ambiguous);
    assert!(!result.can_apply_automatically());
}
