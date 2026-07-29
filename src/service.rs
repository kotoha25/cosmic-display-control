// SPDX-License-Identifier: MPL-2.0

//! Deterministic application state and reversible transaction coordination.
// Service methods all use the documented ServiceError transaction boundary.
#![allow(clippy::missing_errors_doc, clippy::manual_let_else)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::backend::{BackendError, BackendEvent, OutputBackend, TestResult};
use crate::domain::{
    ConfigurationDraft, DisplayConfiguration, ObservedSnapshot, SnapshotGeneration, TransactionId,
    ValidationIssue, configuration_matches_snapshot, normalize, rebase_draft, validate,
};
use crate::persistence::{ConfigurationStore, RecoveryState, StoreError, StoredConfiguration};

pub const CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_STALE_ATTEMPTS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MonotonicMillis(pub u64);

impl MonotonicMillis {
    #[must_use]
    pub fn saturating_add(self, duration: Duration) -> Self {
        Self(
            self.0
                .saturating_add(duration.as_millis().try_into().unwrap_or(u64::MAX)),
        )
    }
}

#[async_trait]
pub trait Clock: Send + Sync {
    fn now(&self) -> MonotonicMillis;
    async fn wait_until(&self, deadline: MonotonicMillis);
}

pub struct TokioClock {
    origin: std::time::Instant,
}

impl Default for TokioClock {
    fn default() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

#[async_trait]
impl Clock for TokioClock {
    fn now(&self) -> MonotonicMillis {
        MonotonicMillis(
            self.origin
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        )
    }

    async fn wait_until(&self, deadline: MonotonicMillis) {
        let remaining = deadline.0.saturating_sub(self.now().0);
        tokio::time::sleep(Duration::from_millis(remaining)).await;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlayRequest {
    Confirm {
        transaction: TransactionId,
        seconds_remaining: u64,
    },
    Dismiss,
}

#[derive(Debug, thiserror::Error)]
#[error("overlay service is unavailable: {0}")]
pub struct OverlayError(pub String);

#[async_trait]
pub trait NotificationOverlay: Send + Sync {
    async fn show(&self, request: OverlayRequest) -> Result<(), OverlayError>;
}

#[derive(Default)]
pub struct NoopOverlay;

#[async_trait]
impl NotificationOverlay for NoopOverlay {
    async fn show(&self, _request: OverlayRequest) -> Result<(), OverlayError> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransactionState {
    Idle,
    Testing {
        id: TransactionId,
    },
    Applying {
        id: TransactionId,
        candidate: DisplayConfiguration,
        rollback: DisplayConfiguration,
    },
    AwaitingConfirmation {
        id: TransactionId,
        candidate: DisplayConfiguration,
        rollback: DisplayConfiguration,
        deadline: MonotonicMillis,
    },
    Reverting {
        id: TransactionId,
    },
    Failed(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("configuration is invalid")]
    Validation(Vec<ValidationIssue>),
    #[error(transparent)]
    Backend(#[from] BackendError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("no transaction is awaiting confirmation")]
    NotAwaitingConfirmation,
    #[error("a display transaction is already active")]
    TransactionActive,
    #[error("connected displays changed while preparing the configuration")]
    OutputsChanged,
    #[error("display state kept changing while applying the configuration")]
    OutputStateChanging,
}

#[derive(Clone)]
struct RollbackAnchor {
    transaction: TransactionId,
    configuration: DisplayConfiguration,
    stored: StoredConfiguration,
    baseline_generation: SnapshotGeneration,
}

pub struct DisplayService {
    backend: Arc<dyn OutputBackend>,
    store: Arc<dyn ConfigurationStore>,
    clock: Arc<dyn Clock>,
    overlay: Arc<dyn NotificationOverlay>,
    pub observed: ObservedSnapshot,
    pub draft: ConfigurationDraft,
    pub confirmed: DisplayConfiguration,
    pub transaction: TransactionState,
    recovery: RecoveryState,
    next_transaction: u64,
}

impl DisplayService {
    pub fn reset_failed_transaction(&mut self) {
        if matches!(self.transaction, TransactionState::Failed(_)) {
            self.transaction = TransactionState::Idle;
        }
    }

    pub async fn dismiss_failure(&mut self) -> Result<(), ServiceError> {
        if !matches!(self.transaction, TransactionState::Failed(_)) {
            return Ok(());
        }
        self.transaction = TransactionState::Idle;
        if let Err(error) = self.refresh().await {
            self.transaction = TransactionState::Failed(error.to_string());
            return Err(error);
        }
        Ok(())
    }

    pub async fn new(
        backend: Arc<dyn OutputBackend>,
        store: Arc<dyn ConfigurationStore>,
        clock: Arc<dyn Clock>,
        overlay: Arc<dyn NotificationOverlay>,
    ) -> Result<Self, ServiceError> {
        let mut observed = backend.snapshot().await?;
        let mut recovery = store.load().await.unwrap_or_default();
        let observed_configuration = DisplayConfiguration::from_snapshot(&observed);
        let mut confirmed = observed_configuration.clone();
        if let Some(pending) = recovery.pending_rollback.take()
            && let Some(rollback) = pending.resolve(&observed)
            && validate(&observed, &rollback).is_empty()
        {
            observed = backend
                .restore(TransactionId(0), observed.generation, rollback.clone())
                .await?;
            confirmed = rollback.clone();
            recovery.last_confirmed = Some(StoredConfiguration::capture(&observed, &rollback));
            store.save(recovery.clone()).await?;
        }
        if let Some(last_confirmed) = recovery
            .last_confirmed
            .as_ref()
            .and_then(|stored| stored.resolve(&observed))
        {
            restore_hidden_mirror_settings(&observed, &mut confirmed, &last_confirmed);
        }
        let mut draft = ConfigurationDraft::from_snapshot(&observed);
        draft.configuration.clone_from(&confirmed);
        Ok(Self {
            backend,
            store,
            clock,
            overlay,
            draft,
            observed,
            confirmed,
            transaction: TransactionState::Idle,
            recovery,
            next_transaction: 1,
        })
    }

    pub async fn apply_draft(&mut self) -> Result<TransactionId, ServiceError> {
        let base_snapshot = self.observed.clone();
        self.apply_draft_from(self.draft.clone(), base_snapshot)
            .await
    }

    pub async fn apply_draft_from(
        &mut self,
        draft: ConfigurationDraft,
        mut base_snapshot: ObservedSnapshot,
    ) -> Result<TransactionId, ServiceError> {
        if !matches!(self.transaction, TransactionState::Idle) {
            return Err(ServiceError::TransactionActive);
        }
        self.draft = draft;
        let mut rollback_anchor = None;
        for _ in 0..MAX_STALE_ATTEMPTS {
            if let Err(error) = self.prepare_draft_for_apply(&mut base_snapshot).await {
                if let Some(anchor) = rollback_anchor.as_ref() {
                    self.restore_rollback_anchor(anchor).await?;
                }
                return Err(error);
            }
            match self.apply_draft_once(&mut rollback_anchor).await {
                Err(ServiceError::Backend(BackendError::StaleGeneration)) => {
                    self.transaction = TransactionState::Idle;
                }
                result => return result,
            }
        }
        if let Some(anchor) = rollback_anchor.as_ref() {
            self.restore_rollback_anchor(anchor).await?;
        }
        let error = ServiceError::OutputStateChanging;
        self.transaction = TransactionState::Failed(error.to_string());
        Err(error)
    }

    async fn prepare_draft_for_apply(
        &mut self,
        base_snapshot: &mut ObservedSnapshot,
    ) -> Result<(), ServiceError> {
        normalize_for_apply(&self.observed, &mut self.draft.configuration);
        let latest = self.backend.snapshot().await?;
        if latest.generation == self.draft.base_generation
            && latest.generation == self.observed.generation
        {
            return Ok(());
        }
        let changed_topology = topology_changed(base_snapshot, &latest);
        let refreshed = ConfigurationDraft::from_snapshot(&latest);
        rebase_draft(&mut self.draft, &refreshed, Some(base_snapshot), &latest);
        normalize_for_apply(&latest, &mut self.draft.configuration);
        self.draft.is_stale = changed_topology;
        self.observed = latest.clone();
        *base_snapshot = latest;
        if changed_topology {
            return Err(ServiceError::OutputsChanged);
        }
        Ok(())
    }

    async fn apply_draft_once(
        &mut self,
        rollback_anchor: &mut Option<RollbackAnchor>,
    ) -> Result<TransactionId, ServiceError> {
        normalize_for_apply(&self.observed, &mut self.draft.configuration);
        let issues = validate(&self.observed, &self.draft.configuration);
        if !issues.is_empty() {
            return Err(ServiceError::Validation(issues));
        }
        let id = TransactionId(self.next_transaction);
        self.next_transaction = self.next_transaction.saturating_add(1);
        let candidate = self.draft.configuration.clone();
        self.transaction = TransactionState::Testing { id };
        let test_result = match self
            .backend
            .test(id, self.draft.base_generation, candidate.clone())
            .await
        {
            Ok(result) => result,
            Err(error) => {
                self.transaction = TransactionState::Failed(error.to_string());
                return Err(error.into());
            }
        };
        self.preserve_rollback_anchor(rollback_anchor, id, test_result)
            .await?;
        let Some(anchor) = rollback_anchor.as_ref() else {
            let error =
                BackendError::InvalidData("tested transaction has no rollback state".into());
            self.transaction = TransactionState::Failed(error.to_string());
            return Err(error.into());
        };
        let rollback = anchor.configuration.clone();
        self.transaction = TransactionState::Applying {
            id,
            candidate: candidate.clone(),
            rollback: rollback.clone(),
        };
        let applied_snapshot = match self
            .backend
            .apply(id, self.draft.base_generation, candidate.clone())
            .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.transaction = TransactionState::Failed(error.to_string());
                return Err(error.into());
            }
        };
        let TransactionState::Applying {
            id,
            candidate,
            rollback,
        } = self.transaction.clone()
        else {
            return Err(ServiceError::TransactionActive);
        };
        let changed_topology = topology_changed(&self.observed, &applied_snapshot);
        self.observed = applied_snapshot;
        let deadline = self.clock.now().saturating_add(CONFIRMATION_TIMEOUT);
        self.transaction = TransactionState::AwaitingConfirmation {
            id,
            candidate,
            rollback,
            deadline,
        };
        if changed_topology {
            self.revert().await?;
            return Err(ServiceError::OutputsChanged);
        }
        let _ = self
            .overlay
            .show(OverlayRequest::Confirm {
                transaction: id,
                seconds_remaining: CONFIRMATION_TIMEOUT.as_secs(),
            })
            .await;
        Ok(id)
    }

    async fn preserve_rollback_anchor(
        &mut self,
        rollback_anchor: &mut Option<RollbackAnchor>,
        id: TransactionId,
        test_result: TestResult,
    ) -> Result<(), ServiceError> {
        if rollback_anchor.is_none() {
            let configuration = DisplayConfiguration::from_snapshot(&test_result.baseline);
            let stored = StoredConfiguration::capture(&test_result.baseline, &configuration);
            tracing::debug!(
                ?id,
                baseline_generation = test_result.baseline.generation.0,
                accepted_generation = test_result.accepted_generation.0,
                outputs = configuration.outputs.len(),
                "captured stable pre-test display rollback"
            );
            *rollback_anchor = Some(RollbackAnchor {
                transaction: id,
                configuration,
                stored,
                baseline_generation: test_result.baseline.generation,
            });
        } else if let Some(anchor) = rollback_anchor.as_ref() {
            tracing::debug!(
                ?id,
                baseline_generation = anchor.baseline_generation.0,
                outputs = anchor.configuration.outputs.len(),
                "reusing stable display rollback after retry"
            );
        }
        let Some(anchor) = rollback_anchor.as_ref() else {
            return Ok(());
        };
        if self.recovery.pending_rollback.as_ref() != Some(&anchor.stored) {
            self.recovery.pending_rollback = Some(anchor.stored.clone());
            self.store.save(self.recovery.clone()).await?;
        }
        Ok(())
    }

    async fn restore_rollback_anchor(
        &mut self,
        anchor: &RollbackAnchor,
    ) -> Result<(), ServiceError> {
        tracing::debug!(
            transaction = ?anchor.transaction,
            baseline_generation = anchor.baseline_generation.0,
            outputs = anchor.configuration.outputs.len(),
            "restoring stable display rollback after interrupted apply"
        );
        self.transaction = TransactionState::Applying {
            id: anchor.transaction,
            candidate: self.draft.configuration.clone(),
            rollback: anchor.configuration.clone(),
        };
        self.revert().await
    }

    pub async fn handle_backend_event(&mut self, event: BackendEvent) -> Result<(), ServiceError> {
        match event {
            BackendEvent::Snapshot(snapshot) => {
                let topology_changed = topology_changed(&self.observed, &snapshot);
                self.observed = snapshot;
                match self.transaction.clone() {
                    TransactionState::AwaitingConfirmation { .. } if topology_changed => {
                        self.revert().await?;
                    }
                    TransactionState::Idle => {
                        reconcile_draft(&mut self.draft, &self.observed);
                    }
                    _ => {}
                }
            }
            BackendEvent::Rejected { error, .. } => {
                self.transaction = TransactionState::Failed(error.to_string());
            }
            BackendEvent::Disconnected => {
                self.transaction = TransactionState::Failed(BackendError::Disconnected.to_string());
            }
            BackendEvent::TestSucceeded { .. } | BackendEvent::ApplyAccepted { .. } => {}
        }
        Ok(())
    }

    pub async fn confirm(&mut self) -> Result<(), ServiceError> {
        let TransactionState::AwaitingConfirmation { candidate, .. } = self.transaction.clone()
        else {
            return Err(ServiceError::NotAwaitingConfirmation);
        };
        self.confirmed = candidate.clone();
        self.draft.base_generation = self.observed.generation;
        self.draft.configuration = candidate.clone();
        self.draft.is_stale = false;
        self.recovery.last_confirmed =
            Some(StoredConfiguration::capture(&self.observed, &candidate));
        self.recovery.pending_rollback = None;
        self.store.save(self.recovery.clone()).await?;
        self.transaction = TransactionState::Idle;
        let _ = self.overlay.show(OverlayRequest::Dismiss).await;
        Ok(())
    }

    pub async fn tick(&mut self) -> Result<(), ServiceError> {
        if let TransactionState::AwaitingConfirmation { deadline, .. } = self.transaction
            && self.clock.now() >= deadline
        {
            self.revert().await?;
        }
        Ok(())
    }

    #[must_use]
    pub fn confirmation_seconds_remaining(&self) -> Option<u64> {
        let TransactionState::AwaitingConfirmation { deadline, .. } = self.transaction else {
            return None;
        };
        let remaining_millis = deadline.0.saturating_sub(self.clock.now().0);
        Some(remaining_millis.div_ceil(1_000))
    }

    pub async fn revert(&mut self) -> Result<(), ServiceError> {
        let (id, rollback) = match self.transaction.clone() {
            TransactionState::AwaitingConfirmation { id, rollback, .. }
            | TransactionState::Applying { id, rollback, .. } => (id, rollback),
            _ => return Err(ServiceError::NotAwaitingConfirmation),
        };
        tracing::debug!(
            ?id,
            outputs = rollback.outputs.len(),
            "starting display rollback"
        );
        self.transaction = TransactionState::Reverting { id };
        let mut restored = None;
        for _ in 0..MAX_STALE_ATTEMPTS {
            let latest = match self.backend.snapshot().await {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    self.transaction = TransactionState::Failed(error.to_string());
                    return Err(error.into());
                }
            };
            self.observed = latest;
            let candidate = safe_reconcile(&self.observed, rollback.clone());
            let issues = validate(&self.observed, &candidate);
            if !issues.is_empty() {
                let error = ServiceError::Validation(issues);
                self.transaction = TransactionState::Failed(error.to_string());
                return Err(error);
            }
            match self
                .backend
                .restore(id, self.observed.generation, candidate.clone())
                .await
            {
                Ok(snapshot) if configuration_matches_snapshot(&candidate, &snapshot) => {
                    tracing::debug!(
                        ?id,
                        restored_generation = snapshot.generation.0,
                        "confirmed restored display configuration"
                    );
                    restored = Some((snapshot, candidate));
                    break;
                }
                Ok(_) => {
                    let error = BackendError::Rejected(
                        "the compositor did not confirm the restored configuration".into(),
                    );
                    self.transaction = TransactionState::Failed(error.to_string());
                    return Err(error.into());
                }
                Err(BackendError::StaleGeneration) => {}
                Err(error) => {
                    self.transaction = TransactionState::Failed(error.to_string());
                    return Err(error.into());
                }
            }
        }
        let Some((restored_snapshot, restored_configuration)) = restored else {
            let error = ServiceError::OutputStateChanging;
            self.transaction = TransactionState::Failed(error.to_string());
            return Err(error);
        };
        self.observed = restored_snapshot;
        self.confirmed = restored_configuration.clone();
        self.draft.base_generation = self.observed.generation;
        self.draft.configuration = restored_configuration;
        self.draft.is_stale = false;
        let mut recovery = self.recovery.clone();
        recovery.pending_rollback = None;
        if let Err(error) = self.store.save(recovery.clone()).await {
            self.transaction = TransactionState::Failed(error.to_string());
            return Err(error.into());
        }
        self.recovery = recovery;
        self.transaction = TransactionState::Idle;
        let _ = self.overlay.show(OverlayRequest::Dismiss).await;
        Ok(())
    }

    pub async fn refresh(&mut self) -> Result<(), ServiceError> {
        let snapshot = self.backend.snapshot().await?;
        if snapshot.generation != self.observed.generation {
            self.handle_backend_event(BackendEvent::Snapshot(snapshot))
                .await?;
        }
        Ok(())
    }
}

fn normalize_for_apply(observed: &ObservedSnapshot, configuration: &mut DisplayConfiguration) {
    let observed_configuration = DisplayConfiguration::from_snapshot(observed);
    let mirror_relationship_changed = configuration.outputs.iter().any(|(id, output)| {
        observed_configuration
            .outputs
            .get(id)
            .is_some_and(|observed| observed.mirror_of != output.mirror_of)
    });
    if !mirror_relationship_changed {
        normalize(configuration);
    }
}

fn topology_changed(previous: &ObservedSnapshot, current: &ObservedSnapshot) -> bool {
    let identities = |snapshot: &ObservedSnapshot| {
        snapshot
            .outputs
            .values()
            .map(|output| {
                (
                    output.identity.connector.clone(),
                    output.identity.make.clone(),
                    output.identity.model.clone(),
                    output.identity.serial.clone(),
                )
            })
            .collect::<std::collections::BTreeSet<_>>()
    };
    identities(previous) != identities(current)
}

fn reconcile_draft(draft: &mut ConfigurationDraft, snapshot: &ObservedSnapshot) {
    let observed = DisplayConfiguration::from_snapshot(snapshot);
    draft
        .configuration
        .outputs
        .retain(|id, _| snapshot.outputs.contains_key(id));
    for (&id, output) in &observed.outputs {
        draft
            .configuration
            .outputs
            .entry(id)
            .or_insert_with(|| output.clone());
    }
    draft.base_generation = snapshot.generation;
    draft.is_stale = true;
}

fn restore_hidden_mirror_settings(
    snapshot: &ObservedSnapshot,
    configuration: &mut DisplayConfiguration,
    last_confirmed: &DisplayConfiguration,
) {
    for (&id, current) in &mut configuration.outputs {
        if !current.enabled || current.mirror_of.is_none() {
            continue;
        }
        let Some(previous) = last_confirmed.outputs.get(&id) else {
            continue;
        };
        if previous.mirror_of != current.mirror_of {
            continue;
        }
        let Some(observed) = snapshot.outputs.get(&id) else {
            continue;
        };
        if previous
            .mode
            .is_some_and(|mode| observed.modes.iter().any(|candidate| candidate.id == mode))
        {
            current.mode = previous.mode;
        }
        current.position = previous.position;
        current.scale = previous.scale;
        current.transform = previous.transform;
    }
}

fn safe_reconcile(
    snapshot: &ObservedSnapshot,
    mut configuration: DisplayConfiguration,
) -> DisplayConfiguration {
    configuration
        .outputs
        .retain(|id, _| snapshot.outputs.contains_key(id));
    for (&id, output) in &DisplayConfiguration::from_snapshot(snapshot).outputs {
        configuration
            .outputs
            .entry(id)
            .or_insert_with(|| output.clone());
    }
    if validate(snapshot, &configuration)
        .iter()
        .any(|issue| matches!(issue, ValidationIssue::NoActiveOutput))
        && let Some((&id, observed)) = snapshot.outputs.first_key_value()
        && let Some(output) = configuration.outputs.get_mut(&id)
    {
        output.enabled = true;
        output.mode = observed
            .modes
            .iter()
            .find(|mode| mode.preferred)
            .or_else(|| observed.modes.first())
            .map(|mode| mode.id);
        output.mirror_of = None;
        configuration.xwayland_primary = Some(id);
    }
    configuration
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        DisplayConfiguration, MirrorRequest, OutputId, extend_configuration, plan_mirror,
    };
    use crate::persistence::{ConfigurationStore, MemoryConfigurationStore};
    use crate::test_support::{MockBackend, snapshot};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Default)]
    struct FakeClock(AtomicU64);

    impl FakeClock {
        fn advance(&self, duration: Duration) {
            self.0.fetch_add(
                duration.as_millis().try_into().unwrap_or(u64::MAX),
                Ordering::SeqCst,
            );
        }
    }

    #[async_trait]
    impl Clock for FakeClock {
        fn now(&self) -> MonotonicMillis {
            MonotonicMillis(self.0.load(Ordering::SeqCst))
        }

        async fn wait_until(&self, _deadline: MonotonicMillis) {}
    }

    #[tokio::test]
    async fn apply_confirm_persists_last_known_good() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let clock = Arc::new(FakeClock::default());
        let mut service =
            DisplayService::new(backend.clone(), store.clone(), clock, Arc::new(NoopOverlay))
                .await
                .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = false;
        service.apply_draft().await.unwrap();
        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        service.confirm().await.unwrap();
        assert!(store.load().await.unwrap().last_confirmed.is_some());

        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = true;
        service.apply_draft().await.unwrap();
        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        assert_eq!(service.confirmation_seconds_remaining(), Some(20));
    }

    #[test]
    fn restores_settings_hidden_for_a_confirmed_mirror_target() {
        let mut observed = snapshot(2);
        let mut confirmed = DisplayConfiguration::from_snapshot(&observed);
        let target_before_mirroring = confirmed.outputs[&OutputId(2)].clone();
        confirmed.outputs.get_mut(&OutputId(2)).unwrap().mirror_of = Some(OutputId(1));
        let stored = StoredConfiguration::capture(&observed, &confirmed);

        let source_position = observed.outputs[&OutputId(1)].position;
        let target = observed.outputs.get_mut(&OutputId(2)).unwrap();
        target.current_mode = None;
        target.position = source_position;
        target.mirroring = Some(OutputId(1));
        let mut current = DisplayConfiguration::from_snapshot(&observed);
        let resolved = stored.resolve(&observed).unwrap();

        restore_hidden_mirror_settings(&observed, &mut current, &resolved);

        let restored = &current.outputs[&OutputId(2)];
        assert_eq!(restored.mode, target_before_mirroring.mode);
        assert_eq!(restored.position, target_before_mirroring.position);
        assert_eq!(restored.scale, target_before_mirroring.scale);
        assert_eq!(restored.transform, target_before_mirroring.transform);
        assert_eq!(restored.mirror_of, Some(OutputId(1)));
    }

    #[tokio::test]
    async fn startup_restores_hidden_settings_from_last_confirmed_state() {
        let backend = Arc::new(MockBackend::new(2));
        let initial = backend.snapshot().await.unwrap();
        let mut confirmed = DisplayConfiguration::from_snapshot(&initial);
        confirmed.outputs.get_mut(&OutputId(2)).unwrap().mirror_of = Some(OutputId(1));
        let expected = confirmed.outputs[&OutputId(2)].clone();
        let store = Arc::new(MemoryConfigurationStore::default());
        store
            .save(RecoveryState {
                last_confirmed: Some(StoredConfiguration::capture(&initial, &confirmed)),
                pending_rollback: None,
            })
            .await
            .unwrap();

        let mut compositor_state = confirmed;
        let target = compositor_state.outputs.get_mut(&OutputId(2)).unwrap();
        target.mode = None;
        target.position = initial.outputs[&OutputId(1)].position;
        backend
            .apply(TransactionId(99), initial.generation, compositor_state)
            .await
            .unwrap();

        let service = DisplayService::new(
            backend,
            store,
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();

        let restored = &service.draft.configuration.outputs[&OutputId(2)];
        assert_eq!(restored.mode, expected.mode);
        assert_eq!(restored.position, expected.position);
        assert_eq!(restored.scale, expected.scale);
        assert_eq!(restored.transform, expected.transform);
        assert_eq!(restored.mirror_of, Some(OutputId(1)));
    }

    #[tokio::test]
    async fn startup_restores_and_clears_a_pending_mirror_rollback() {
        let backend = Arc::new(MockBackend::new(2));
        let initial = backend.snapshot().await.unwrap();
        let mut mirror = DisplayConfiguration::from_snapshot(&initial);
        mirror.outputs.get_mut(&OutputId(2)).unwrap().mirror_of = Some(OutputId(1));
        let store = Arc::new(MemoryConfigurationStore::default());
        store
            .save(RecoveryState {
                last_confirmed: None,
                pending_rollback: Some(StoredConfiguration::capture(&initial, &mirror)),
            })
            .await
            .unwrap();

        let service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();

        assert_eq!(
            service.observed.outputs[&OutputId(2)].mirroring,
            Some(OutputId(1))
        );
        assert!(store.load().await.unwrap().pending_rollback.is_none());
    }

    #[tokio::test]
    async fn dismissing_failure_resets_and_refreshes_the_authoritative_service_state() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service.transaction = TransactionState::Failed("fixture".into());
        backend.hotplug(3).await;

        service.dismiss_failure().await.unwrap();

        assert!(matches!(service.transaction, TransactionState::Idle));
        assert_eq!(service.observed.outputs.len(), 3);
        assert_eq!(service.draft.configuration.outputs.len(), 3);
    }

    #[tokio::test]
    async fn mirror_plan_uses_the_transaction_and_confirmation_flow() {
        let backend = Arc::new(MockBackend::new(3));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let source_position = service.draft.configuration.outputs[&OutputId(2)].position;
        let target_mode = service.draft.configuration.outputs[&OutputId(1)].mode;
        let primary = service.draft.configuration.xwayland_primary;
        let plan = plan_mirror(
            &service.observed,
            &service.draft.configuration,
            &MirrorRequest {
                output_ids: vec![OutputId(1), OutputId(2)],
                preferred_source: Some(OutputId(2)),
            },
        )
        .unwrap();
        service.draft.configuration = plan.configuration;

        service.apply_draft().await.unwrap();

        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        let applied = backend.snapshot().await.unwrap();
        assert_eq!(applied.outputs[&OutputId(1)].mirroring, Some(OutputId(2)));
        assert_eq!(applied.outputs[&OutputId(3)].mirroring, None);
        assert_eq!(applied.outputs[&OutputId(2)].position, source_position);
        assert_eq!(applied.outputs[&OutputId(1)].current_mode, target_mode);
        assert_eq!(
            applied
                .outputs
                .iter()
                .find_map(|(&id, output)| output.is_xwayland_primary.then_some(id)),
            primary
        );
        assert!(store.load().await.unwrap().pending_rollback.is_some());

        service.confirm().await.unwrap();
        assert!(store.load().await.unwrap().pending_rollback.is_none());
    }

    #[tokio::test]
    async fn confirmed_extend_clears_persisted_mirror_state_and_survives_restart() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let mirror = plan_mirror(
            &service.observed,
            &service.draft.configuration,
            &MirrorRequest {
                output_ids: vec![OutputId(1), OutputId(2)],
                preferred_source: Some(OutputId(1)),
            },
        )
        .unwrap();
        service.draft.configuration = mirror.configuration;
        service.apply_draft().await.unwrap();
        service.confirm().await.unwrap();
        assert!(
            store
                .load()
                .await
                .unwrap()
                .last_confirmed
                .unwrap()
                .outputs
                .iter()
                .any(|output| output.mirror_connector.is_some())
        );

        service.draft.configuration =
            extend_configuration(&service.observed, &service.draft.configuration).unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .position = crate::domain::Point { x: -1_920, y: 0 };
        backend.expose_tested_configuration_after_test().await;
        assert_eq!(
            service.apply_draft().await.unwrap(),
            TransactionId(2),
            "the tested Extend candidate must apply without a stale retry"
        );
        service.confirm().await.unwrap();

        let recovery = store.load().await.unwrap();
        assert!(
            recovery
                .last_confirmed
                .as_ref()
                .unwrap()
                .outputs
                .iter()
                .all(|output| output.mirror_connector.is_none())
        );
        assert!(
            service
                .observed
                .outputs
                .values()
                .all(|output| output.mirroring.is_none())
        );
        assert_eq!(
            service.observed.outputs[&OutputId(2)].position,
            crate::domain::Point { x: -1_920, y: 0 }
        );
        assert_eq!(
            service.observed.outputs[&OutputId(1)].position,
            crate::domain::Point { x: 0, y: 0 }
        );

        let restarted = DisplayService::new(
            backend,
            store,
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        assert!(
            restarted
                .draft
                .configuration
                .outputs
                .values()
                .all(|output| output.mirror_of.is_none())
        );
    }

    #[tokio::test]
    async fn revert_to_mirror_accepts_hidden_target_properties_and_restores_the_draft() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let independent_target = service.draft.configuration.outputs[&OutputId(2)].clone();
        service.draft.configuration = plan_mirror(
            &service.observed,
            &service.draft.configuration,
            &MirrorRequest {
                output_ids: vec![OutputId(1), OutputId(2)],
                preferred_source: Some(OutputId(1)),
            },
        )
        .unwrap()
        .configuration;
        service.apply_draft().await.unwrap();
        service.confirm().await.unwrap();

        service.draft.configuration =
            extend_configuration(&service.observed, &service.draft.configuration).unwrap();
        service.apply_draft().await.unwrap();
        backend.hide_mirror_target_properties_next_apply().await;
        service.revert().await.unwrap();

        assert!(matches!(service.transaction, TransactionState::Idle));
        assert_eq!(
            service.observed.outputs[&OutputId(2)].mirroring,
            Some(OutputId(1))
        );
        assert_eq!(service.observed.outputs[&OutputId(2)].current_mode, None);
        let restored = &service.draft.configuration.outputs[&OutputId(2)];
        assert_eq!(restored.mirror_of, Some(OutputId(1)));
        assert_eq!(restored.mode, independent_target.mode);
        assert_eq!(restored.position, independent_target.position);
        assert!(store.load().await.unwrap().pending_rollback.is_none());
    }

    #[tokio::test]
    async fn mirror_transaction_adds_a_target_when_an_existing_target_has_no_mode() {
        let backend = Arc::new(MockBackend::new(3));
        let initial = backend.snapshot().await.unwrap();
        let mut active_mirror = DisplayConfiguration::from_snapshot(&initial);
        let existing_target = active_mirror.outputs.get_mut(&OutputId(2)).unwrap();
        existing_target.mode = None;
        existing_target.mirror_of = Some(OutputId(1));
        backend
            .apply(TransactionId(99), initial.generation, active_mirror)
            .await
            .unwrap();
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let plan = plan_mirror(
            &service.observed,
            &service.draft.configuration,
            &MirrorRequest {
                output_ids: vec![OutputId(1), OutputId(2), OutputId(3)],
                preferred_source: Some(OutputId(1)),
            },
        )
        .unwrap();
        service.draft.configuration = plan.configuration;

        service.apply_draft().await.unwrap();

        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        let applied = backend.snapshot().await.unwrap();
        assert_eq!(applied.outputs[&OutputId(2)].current_mode, None);
        assert_eq!(applied.outputs[&OutputId(2)].mirroring, Some(OutputId(1)));
        assert_eq!(applied.outputs[&OutputId(3)].mirroring, Some(OutputId(1)));
    }

    #[tokio::test]
    async fn countdown_timeout_restores_previous_configuration() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let clock = Arc::new(FakeClock::default());
        let mut service =
            DisplayService::new(backend.clone(), store, clock.clone(), Arc::new(NoopOverlay))
                .await
                .unwrap();
        let original = DisplayConfiguration::from_snapshot(&backend.snapshot().await.unwrap());
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = false;
        service.apply_draft().await.unwrap();
        assert_eq!(service.confirmation_seconds_remaining(), Some(20));
        clock.advance(Duration::from_secs(13));
        assert_eq!(service.confirmation_seconds_remaining(), Some(7));
        clock.advance(Duration::from_secs(7));
        service.tick().await.unwrap();
        let restored_snapshot = backend.snapshot().await.unwrap();
        assert_eq!(
            DisplayConfiguration::from_snapshot(&restored_snapshot),
            original
        );
        assert_eq!(service.observed.generation, restored_snapshot.generation);
        assert_eq!(service.draft.base_generation, restored_snapshot.generation);
        assert!(!service.draft.is_stale);

        service.refresh().await.unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));
        service.apply_draft().await.unwrap();
        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
    }

    #[tokio::test]
    async fn resolution_change_enters_confirmation_without_snapshot_polling() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));

        service.apply_draft().await.unwrap();

        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        assert_eq!(service.confirmation_seconds_remaining(), Some(20));
        assert_eq!(
            backend.snapshot().await.unwrap().outputs[&OutputId(2)].current_mode,
            Some(crate::domain::ModeId(2))
        );
    }

    #[tokio::test]
    async fn confirmed_change_survives_the_original_deadline() {
        let backend = Arc::new(MockBackend::new(2));
        let clock = Arc::new(FakeClock::default());
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            clock.clone(),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));

        service.apply_draft().await.unwrap();
        service.confirm().await.unwrap();
        clock.advance(CONFIRMATION_TIMEOUT);
        service.tick().await.unwrap();

        assert!(matches!(service.transaction, TransactionState::Idle));
        assert_eq!(
            backend.snapshot().await.unwrap().outputs[&OutputId(2)].current_mode,
            Some(crate::domain::ModeId(2))
        );
    }

    #[tokio::test]
    async fn explicit_revert_restores_the_immediately_previous_state() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let original = DisplayConfiguration::from_snapshot(&backend.snapshot().await.unwrap());
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));

        service.apply_draft().await.unwrap();
        service.revert().await.unwrap();

        assert!(matches!(service.transaction, TransactionState::Idle));
        assert_eq!(
            DisplayConfiguration::from_snapshot(&backend.snapshot().await.unwrap()),
            original
        );
        assert_eq!(
            service.observed.generation,
            backend.snapshot().await.unwrap().generation
        );
        assert_eq!(service.draft.base_generation, service.observed.generation);
        assert!(!service.draft.is_stale);
    }

    #[tokio::test]
    async fn revert_preserves_pre_test_state_when_test_events_make_apply_stale() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let baseline = backend.snapshot().await.unwrap();
        let original = DisplayConfiguration::from_snapshot(&baseline);
        let stored_original = StoredConfiguration::capture(&baseline, &original);
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));
        backend.expose_tested_configuration_after_test().await;

        assert_eq!(
            service.apply_draft().await.unwrap(),
            TransactionId(1),
            "the tested candidate must apply without replacing the transaction"
        );

        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        assert_eq!(
            store.load().await.unwrap().pending_rollback,
            Some(stored_original)
        );
        service.revert().await.unwrap();
        assert_eq!(
            DisplayConfiguration::from_snapshot(&backend.snapshot().await.unwrap()),
            original
        );
    }

    #[tokio::test]
    async fn timeout_preserves_pre_test_state_when_test_events_make_apply_stale() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let clock = Arc::new(FakeClock::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            clock.clone(),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let original = DisplayConfiguration::from_snapshot(&backend.snapshot().await.unwrap());
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));
        backend.expose_tested_configuration_after_test().await;

        service.apply_draft().await.unwrap();
        clock.advance(CONFIRMATION_TIMEOUT);
        service.tick().await.unwrap();

        assert!(matches!(service.transaction, TransactionState::Idle));
        assert_eq!(
            DisplayConfiguration::from_snapshot(&backend.snapshot().await.unwrap()),
            original
        );
        assert!(store.load().await.unwrap().pending_rollback.is_none());
    }

    #[tokio::test]
    async fn revert_does_not_clear_recovery_until_the_restored_state_is_observed() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = false;
        service.apply_draft().await.unwrap();
        backend.misreport_unchanged_next_apply().await;

        assert!(service.revert().await.is_err());
        assert!(matches!(service.transaction, TransactionState::Failed(_)));
        assert!(store.load().await.unwrap().pending_rollback.is_some());
        assert!(!backend.snapshot().await.unwrap().outputs[&OutputId(2)].enabled);
    }

    #[tokio::test]
    async fn timeout_does_not_report_success_without_observing_the_rollback() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let clock = Arc::new(FakeClock::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            clock.clone(),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = false;
        service.apply_draft().await.unwrap();
        backend.misreport_unchanged_next_apply().await;
        clock.advance(CONFIRMATION_TIMEOUT);

        assert!(service.tick().await.is_err());
        assert!(matches!(service.transaction, TransactionState::Failed(_)));
        assert!(store.load().await.unwrap().pending_rollback.is_some());
    }

    #[tokio::test]
    async fn revert_retries_when_the_output_generation_changes() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let original = DisplayConfiguration::from_snapshot(&backend.snapshot().await.unwrap());
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = false;
        service.apply_draft().await.unwrap();
        backend.reject_next(BackendError::StaleGeneration).await;

        service.revert().await.unwrap();

        assert_eq!(
            DisplayConfiguration::from_snapshot(&backend.snapshot().await.unwrap()),
            original
        );
        assert!(matches!(service.transaction, TransactionState::Idle));
    }

    #[tokio::test]
    async fn failed_restore_keeps_recovery_state_and_enters_recoverable_failure() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = false;
        service.apply_draft().await.unwrap();
        backend
            .reject_apply_next(BackendError::Rejected("restore failed".into()))
            .await;

        assert!(service.revert().await.is_err());
        assert!(matches!(service.transaction, TransactionState::Failed(_)));
        assert!(store.load().await.unwrap().pending_rollback.is_some());
    }

    #[tokio::test]
    async fn failed_post_restore_snapshot_keeps_recovery_state() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = false;
        service.apply_draft().await.unwrap();
        backend
            .reject_snapshot_next(BackendError::Disconnected)
            .await;

        assert!(service.revert().await.is_err());
        assert!(matches!(service.transaction, TransactionState::Failed(_)));
        assert!(store.load().await.unwrap().pending_rollback.is_some());
    }

    #[tokio::test]
    async fn rollback_uses_state_observed_immediately_before_apply() {
        let backend = Arc::new(MockBackend::new(2));
        let clock = Arc::new(FakeClock::default());
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            clock.clone(),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();

        let snapshot = backend.snapshot().await.unwrap();
        let mut externally_changed = DisplayConfiguration::from_snapshot(&snapshot);
        externally_changed
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = false;
        backend
            .apply(TransactionId(99), snapshot.generation, externally_changed)
            .await
            .unwrap();
        service.refresh().await.unwrap();

        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = true;
        service.apply_draft().await.unwrap();
        clock.advance(CONFIRMATION_TIMEOUT);
        service.tick().await.unwrap();

        assert!(!backend.snapshot().await.unwrap().outputs[&OutputId(2)].enabled);
    }

    #[tokio::test]
    async fn hotplug_during_edit_marks_draft_stale_without_losing_survivors() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        backend.hotplug(3).await;
        service
            .handle_backend_event(BackendEvent::Snapshot(backend.snapshot().await.unwrap()))
            .await
            .unwrap();
        assert!(service.draft.is_stale);
        assert_eq!(service.draft.configuration.outputs.len(), 3);
    }

    #[tokio::test]
    async fn backend_rejection_never_enters_confirmation() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        backend
            .reject_next(BackendError::Rejected("fixture rejection".into()))
            .await;
        assert!(service.apply_draft().await.is_err());
        assert!(matches!(service.transaction, TransactionState::Failed(_)));
    }

    #[tokio::test]
    async fn apply_rebases_a_new_generation_without_losing_local_edits() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let base_snapshot = service.observed.clone();
        let mut local = service.draft.clone();
        local
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));
        let external_snapshot = backend.snapshot().await.unwrap();
        backend
            .apply(
                TransactionId(99),
                external_snapshot.generation,
                DisplayConfiguration::from_snapshot(&external_snapshot),
            )
            .await
            .unwrap();

        service
            .apply_draft_from(local, base_snapshot)
            .await
            .unwrap();

        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        assert_eq!(
            backend.snapshot().await.unwrap().outputs[&OutputId(2)].current_mode,
            Some(crate::domain::ModeId(2))
        );
    }

    #[tokio::test]
    async fn stale_test_is_retried_without_user_visible_failure() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));
        backend.reject_next(BackendError::StaleGeneration).await;

        service.apply_draft().await.unwrap();

        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        assert_eq!(service.confirmation_seconds_remaining(), Some(20));
    }

    #[tokio::test]
    async fn two_transient_stale_generations_are_retried_without_user_visible_failure() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        backend
            .reject_next_attempts(BackendError::StaleGeneration, MAX_STALE_ATTEMPTS - 1)
            .await;

        service.apply_draft().await.unwrap();

        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
    }

    #[tokio::test]
    async fn globally_shifted_layout_is_normalized_before_apply() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        for output in service.draft.configuration.outputs.values_mut() {
            output.position.x += 500;
            output.position.y += 700;
        }

        service.apply_draft().await.unwrap();

        let applied = DisplayConfiguration::from_snapshot(&backend.snapshot().await.unwrap());
        assert_eq!(
            applied
                .outputs
                .values()
                .map(|output| output.position.x)
                .min(),
            Some(0)
        );
        assert_eq!(
            applied
                .outputs
                .values()
                .map(|output| output.position.y)
                .min(),
            Some(0)
        );
        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
    }

    #[tokio::test]
    async fn stale_apply_preserves_stable_rollback_and_retries() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));
        backend
            .reject_apply_next(BackendError::StaleGeneration)
            .await;

        service.apply_draft().await.unwrap();

        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        assert!(store.load().await.unwrap().pending_rollback.is_some());
    }

    #[tokio::test]
    async fn equivalent_manager_generation_between_test_and_apply_starts_confirmation() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));
        backend.advance_equivalent_generation_after_test().await;

        service.apply_draft().await.unwrap();

        assert!(matches!(
            service.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ));
        assert_eq!(service.confirmation_seconds_remaining(), Some(20));
    }

    #[tokio::test]
    async fn repeated_stale_generations_end_in_a_recoverable_error() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        backend
            .reject_next_attempts(BackendError::StaleGeneration, MAX_STALE_ATTEMPTS)
            .await;

        assert!(matches!(
            service.apply_draft().await,
            Err(ServiceError::OutputStateChanging)
        ));
        assert!(matches!(service.transaction, TransactionState::Failed(_)));
    }

    #[tokio::test]
    async fn hotplug_before_apply_returns_rebased_draft_for_review() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        let base_snapshot = service.observed.clone();
        let mut local = service.draft.clone();
        local
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(crate::domain::ModeId(2));
        backend.hotplug(3).await;

        assert!(matches!(
            service.apply_draft_from(local, base_snapshot).await,
            Err(ServiceError::OutputsChanged)
        ));
        assert!(matches!(service.transaction, TransactionState::Idle));
        assert_eq!(service.draft.configuration.outputs.len(), 3);
        assert_eq!(
            service.draft.configuration.outputs[&OutputId(2)].mode,
            Some(crate::domain::ModeId(2))
        );
        assert!(service.draft.is_stale);
    }

    #[tokio::test]
    async fn disconnected_apply_preserves_persisted_rollback() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        backend.reject_apply_next(BackendError::Disconnected).await;

        assert!(service.apply_draft().await.is_err());
        assert!(store.load().await.unwrap().pending_rollback.is_some());
    }

    #[tokio::test]
    async fn apply_failure_preserves_persisted_rollback_until_state_is_known() {
        let backend = Arc::new(MockBackend::new(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        let mut service = DisplayService::new(
            backend.clone(),
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        backend
            .reject_apply_next(BackendError::Rejected("fixture rejection".into()))
            .await;

        assert!(service.apply_draft().await.is_err());
        assert!(store.load().await.unwrap().pending_rollback.is_some());
    }

    #[tokio::test]
    async fn hotplug_during_confirmation_reverts_safely() {
        let backend = Arc::new(MockBackend::new(2));
        let mut service = DisplayService::new(
            backend.clone(),
            Arc::new(MemoryConfigurationStore::default()),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();
        service
            .draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .enabled = false;
        service.apply_draft().await.unwrap();
        service
            .handle_backend_event(BackendEvent::Snapshot(backend.snapshot().await.unwrap()))
            .await
            .unwrap();
        backend.hotplug(3).await;
        service
            .handle_backend_event(BackendEvent::Snapshot(backend.snapshot().await.unwrap()))
            .await
            .unwrap();
        assert!(matches!(service.transaction, TransactionState::Idle));
        assert!(
            backend
                .snapshot()
                .await
                .unwrap()
                .outputs
                .values()
                .any(|output| output.enabled)
        );
    }
}
