// SPDX-License-Identifier: MPL-2.0

use cosmic_display_control::domain::DisplayConfiguration;
use cosmic_display_control::persistence::{
    ConfigurationStore, FileConfigurationStore, HISTORY_LIMIT, ProfilePreferences, RecoveryState,
    StoreError, export_profile_json, import_profile_json, push_history,
};
use cosmic_display_control::profile::{AutomationAction, ProfileKind, capture_profile};
use cosmic_display_control::test_support::snapshot;

#[test]
fn profile_json_round_trip_resets_automatic_action() {
    let observed = snapshot(2);
    let profile = capture_profile(
        7,
        "Desk",
        ProfileKind::Manual,
        &observed,
        &DisplayConfiguration::from_snapshot(&observed),
        AutomationAction::ApplyAutomatically,
    );

    let bytes = export_profile_json(&profile).unwrap();
    let imported = import_profile_json(&bytes, 42, &[]).unwrap();

    assert_eq!(imported.id.0, 42);
    assert_eq!(imported.name, "Desk");
    assert_eq!(imported.action, AutomationAction::Ask);
}

#[test]
fn anonymized_documentation_example_is_importable() {
    let imported = import_profile_json(
        include_bytes!("../docs/examples/profile-anonymized.json"),
        9,
        &[],
    )
    .unwrap();

    assert_eq!(imported.id.0, 9);
    assert_eq!(imported.name, "Example desk");
    assert_eq!(imported.action, AutomationAction::Ask);
}

#[tokio::test]
async fn file_store_serializes_display_operations_between_processes() {
    let path = std::env::temp_dir().join(format!(
        "cosmic-display-operation-lock-{}.ron",
        std::process::id()
    ));
    let first = FileConfigurationStore::new(path.clone());
    let second = FileConfigurationStore::new(path.clone());

    let lease = first.acquire_operation().await.unwrap();
    assert!(matches!(
        second.acquire_operation().await,
        Err(StoreError::OperationBusy)
    ));
    drop(lease);
    assert!(second.acquire_operation().await.is_ok());

    let _ = std::fs::remove_file(path.with_extension("operation.lock"));
}

#[test]
fn corrupt_and_future_profile_exports_are_rejected() {
    assert!(matches!(
        import_profile_json(b"{broken", 1, &[]),
        Err(StoreError::Corrupt(_))
    ));
    assert!(matches!(
        import_profile_json(
            br#"{"format":"cosmic-display-control-profile","version":99,"profile":{}}"#,
            1,
            &[]
        ),
        Err(StoreError::UnsupportedVersion(99))
    ));
}

#[test]
fn history_keeps_only_the_ten_latest_distinct_configurations() {
    let mut state = RecoveryState {
        preferences: ProfilePreferences::default(),
        ..RecoveryState::default()
    };
    for count in 1_usize..=12 {
        let observed = snapshot(count % 4 + 1);
        push_history(
            &mut state,
            cosmic_display_control::persistence::StoredConfiguration::capture(
                &observed,
                &DisplayConfiguration::from_snapshot(&observed),
            ),
        );
    }

    assert_eq!(state.history.len(), HISTORY_LIMIT);
}
