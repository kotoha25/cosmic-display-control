// SPDX-License-Identifier: MPL-2.0

use std::sync::Arc;

use async_trait::async_trait;
use cosmic_display_control::persistence::{
    ConfigurationStore, HISTORY_LIMIT, MemoryConfigurationStore,
};
use cosmic_display_control::profile::{AutomationAction, ProfileKind};
use cosmic_display_control::service::{
    DisplayService, NoopOverlay, NotificationOverlay, OverlayError, OverlayRequest, TokioClock,
};
use cosmic_display_control::test_support::MockBackend;

#[tokio::test]
async fn confirming_a_manual_edit_learns_the_topology_and_records_history() {
    let backend = Arc::new(MockBackend::new(2));
    let store = Arc::new(MemoryConfigurationStore::default());
    let mut service = DisplayService::new(
        backend,
        store.clone(),
        Arc::new(TokioClock::default()),
        Arc::new(NoopOverlay),
    )
    .await
    .unwrap();
    service
        .draft
        .configuration
        .outputs
        .values_mut()
        .next()
        .unwrap()
        .position
        .y = 100;

    service.apply_draft().await.unwrap();
    service.confirm().await.unwrap();

    let state = store.load().await.unwrap();
    assert_eq!(state.profiles.len(), 1);
    assert_eq!(state.profiles[0].kind, ProfileKind::Learned);
    assert_eq!(state.profiles[0].action, AutomationAction::Ask);
    assert_eq!(state.history.len(), 2);
    assert!(state.history.len() <= HISTORY_LIMIT);
}

#[tokio::test]
async fn profile_crud_preserves_manual_and_learned_origins() {
    let backend = Arc::new(MockBackend::new(2));
    let store = Arc::new(MemoryConfigurationStore::default());
    let mut service = DisplayService::new(
        backend,
        store,
        Arc::new(TokioClock::default()),
        Arc::new(NoopOverlay),
    )
    .await
    .unwrap();

    let profile = service
        .remember_current_configuration("Desk")
        .await
        .unwrap();
    let copy = service
        .duplicate_profile(profile, "Desk copy")
        .await
        .unwrap();
    service.rename_profile(copy, "Portable").await.unwrap();
    service.delete_profile(profile).await.unwrap();

    assert_eq!(service.profiles().len(), 1);
    assert_eq!(service.profiles()[0].name, "Portable");
    assert_eq!(service.profiles()[0].kind, ProfileKind::Manual);
}

struct ActionableOverlay;

#[async_trait]
impl NotificationOverlay for ActionableOverlay {
    async fn show(&self, _request: OverlayRequest) -> Result<(), OverlayError> {
        Ok(())
    }

    fn supports_actions(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn automatic_profile_application_can_be_undone() {
    let backend = Arc::new(MockBackend::new(2));
    let store = Arc::new(MemoryConfigurationStore::default());
    let mut service = DisplayService::new(
        backend,
        store,
        Arc::new(TokioClock::default()),
        Arc::new(ActionableOverlay),
    )
    .await
    .unwrap();
    let output = *service.draft.configuration.outputs.keys().next().unwrap();

    service
        .draft
        .configuration
        .outputs
        .get_mut(&output)
        .unwrap()
        .position
        .y = 100;
    service.apply_draft().await.unwrap();
    service.confirm().await.unwrap();
    let profile = service
        .remember_current_configuration("Raised")
        .await
        .unwrap();
    service
        .set_profile_action(profile, AutomationAction::ApplyAutomatically)
        .await
        .unwrap();

    service
        .draft
        .configuration
        .outputs
        .get_mut(&output)
        .unwrap()
        .position
        .y = 200;
    service.apply_draft().await.unwrap();
    service.confirm().await.unwrap();
    service.apply_profile_automatically(profile).await.unwrap();
    assert_eq!(service.observed.outputs[&output].position.y, 100);

    service.undo_automatic_profile().await.unwrap();
    assert_eq!(service.observed.outputs[&output].position.y, 200);
}

#[tokio::test]
async fn profile_updates_reload_state_written_by_another_service() {
    let store = Arc::new(MemoryConfigurationStore::default());
    let mut first = DisplayService::new(
        Arc::new(MockBackend::new(2)),
        store.clone(),
        Arc::new(TokioClock::default()),
        Arc::new(NoopOverlay),
    )
    .await
    .unwrap();
    let mut second = DisplayService::new(
        Arc::new(MockBackend::new(2)),
        store.clone(),
        Arc::new(TokioClock::default()),
        Arc::new(NoopOverlay),
    )
    .await
    .unwrap();

    first.remember_current_configuration("Desk").await.unwrap();
    second
        .remember_current_configuration("Mobile")
        .await
        .unwrap();

    let state = store.load().await.unwrap();
    assert_eq!(state.profiles.len(), 2);
    assert!(state.profiles.iter().any(|profile| profile.name == "Desk"));
    assert!(
        state
            .profiles
            .iter()
            .any(|profile| profile.name == "Mobile")
    );
}
