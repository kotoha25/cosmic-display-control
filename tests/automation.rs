// SPDX-License-Identifier: MPL-2.0

use cosmic_display_control::automation::{TopologyDebouncer, TopologyEvent};
use cosmic_display_control::domain::OutputId;
use cosmic_display_control::test_support::snapshot;

#[test]
fn topology_waits_for_the_configured_debounce_window() {
    let observed = snapshot(2);
    let mut debounce = TopologyDebouncer::new(1_500);

    assert_eq!(debounce.observe(&observed, 0), None);
    assert_eq!(debounce.observe(&observed, 1_499), None);
    assert_eq!(
        debounce.observe(&observed, 1_500),
        Some(TopologyEvent::StableStartup)
    );
}

#[test]
fn a_dock_monitor_initializing_restarts_debounce() {
    let initial = snapshot(1);
    let mut docking = snapshot(2);
    docking
        .outputs
        .get_mut(&OutputId(2))
        .unwrap()
        .identity
        .dock_id = Some("dock-a".into());
    let mut initialized = docking.clone();
    initialized.outputs.get_mut(&OutputId(2)).unwrap().enabled = true;
    let mut debounce = TopologyDebouncer::new(1_000);
    assert_eq!(debounce.observe(&initial, 0), None);
    assert_eq!(
        debounce.observe(&initial, 1_000),
        Some(TopologyEvent::StableStartup)
    );
    docking.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
    assert_eq!(debounce.observe(&docking, 1_100), None);
    assert_eq!(debounce.observe(&initialized, 1_900), None);
    assert_eq!(
        debounce.observe(&initialized, 2_900),
        Some(TopologyEvent::DockConnected)
    );
}
