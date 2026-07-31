// SPDX-License-Identifier: MPL-2.0

//! Deterministic application state and reversible transaction coordination.
// Service methods all use the documented ServiceError transaction boundary.
#![allow(clippy::missing_errors_doc, clippy::manual_let_else)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::automation::{MAX_DEBOUNCE_MS, MIN_DEBOUNCE_MS, TopologyDebouncer, TopologyEvent};
use crate::backend::{BackendError, BackendEvent, OutputBackend, TestResult};
use crate::domain::{
    ConfigurationDraft, DisplayConfiguration, ObservedSnapshot, SnapshotGeneration, TransactionId,
    ValidationIssue, configuration_matches_snapshot, normalize, rebase_draft,
    reconcile_activated_output_defaults, validate,
};
use crate::persistence::{
    ConfigurationStore, OperationLease, RecoveryState, StoreError, StoredConfiguration,
    export_profile_json, import_profile_json, push_history,
};
use crate::profile::{
    AutomationAction, AutomationTrigger, DisplayProfile, MatchConfidence, ProfileId, ProfileKind,
    ProfileMatch, capture_profile, match_profile,
};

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
    ProfileSuggested {
        profile: ProfileId,
        name: String,
    },
    ProfileApplied {
        profile: ProfileId,
        name: String,
        undo_available: bool,
    },
    Dismiss,
}

#[derive(Debug, thiserror::Error)]
#[error("overlay service is unavailable: {0}")]
pub struct OverlayError(pub String);

#[async_trait]
pub trait NotificationOverlay: Send + Sync {
    async fn show(&self, request: OverlayRequest) -> Result<(), OverlayError>;

    fn supports_actions(&self) -> bool {
        false
    }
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

impl TransactionState {
    #[must_use]
    pub(crate) const fn awaiting_confirmation_id(&self) -> Option<TransactionId> {
        match self {
            Self::AwaitingConfirmation { id, .. } => Some(*id),
            _ => None,
        }
    }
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
    #[error("display profile {0:?} does not exist")]
    ProfileNotFound(ProfileId),
    #[error("display profile is invalid: {0}")]
    InvalidProfile(String),
    #[error("display profile {0:?} is not safely applicable")]
    ProfileNotApplicable(ProfileId),
    #[error("configuration history entry {0} does not exist")]
    HistoryNotFound(usize),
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
    operation_lease: Option<Box<dyn OperationLease>>,
    topology_debouncer: TopologyDebouncer,
    pending_profile_suggestion: Option<ProfileMatch>,
}

impl DisplayService {
    #[must_use]
    pub fn profiles(&self) -> &[DisplayProfile] {
        &self.recovery.profiles
    }

    #[must_use]
    pub fn history(&self) -> &[StoredConfiguration] {
        &self.recovery.history
    }

    #[must_use]
    pub fn topology_debounce_ms(&self) -> u64 {
        self.recovery.preferences.topology_debounce_ms
    }

    pub async fn set_topology_debounce_ms(&mut self, debounce_ms: u64) -> Result<(), ServiceError> {
        let _lease = self.begin_profile_update().await?;
        let debounce_ms = debounce_ms.clamp(MIN_DEBOUNCE_MS, MAX_DEBOUNCE_MS);
        self.recovery.preferences.topology_debounce_ms = debounce_ms;
        self.topology_debouncer = TopologyDebouncer::new(debounce_ms);
        self.store.save(self.recovery.clone()).await?;
        Ok(())
    }

    pub fn match_profile(&self, id: ProfileId) -> Result<ProfileMatch, ServiceError> {
        let profile = self
            .recovery
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .ok_or(ServiceError::ProfileNotFound(id))?;
        Ok(match_profile(profile, &self.observed))
    }

    #[must_use]
    pub fn pending_profile_suggestion(&self) -> Option<&ProfileMatch> {
        self.pending_profile_suggestion.as_ref()
    }

    pub async fn set_profile_action(
        &mut self,
        id: ProfileId,
        action: AutomationAction,
    ) -> Result<(), ServiceError> {
        let _lease = self.begin_profile_update().await?;
        let profile = self
            .recovery
            .profiles
            .iter_mut()
            .find(|profile| profile.id == id)
            .ok_or(ServiceError::ProfileNotFound(id))?;
        profile.action = action;
        self.store.save(self.recovery.clone()).await?;
        Ok(())
    }

    pub async fn set_profile_trigger(
        &mut self,
        id: ProfileId,
        trigger: AutomationTrigger,
        enabled: bool,
    ) -> Result<(), ServiceError> {
        let _lease = self.begin_profile_update().await?;
        let profile = self
            .recovery
            .profiles
            .iter_mut()
            .find(|profile| profile.id == id)
            .ok_or(ServiceError::ProfileNotFound(id))?;
        if enabled {
            profile.triggers.insert(trigger);
        } else {
            profile.triggers.remove(&trigger);
        }
        self.store.save(self.recovery.clone()).await?;
        Ok(())
    }

    pub fn prepare_profile(&mut self, id: ProfileId) -> Result<ProfileMatch, ServiceError> {
        let result = self.match_profile(id)?;
        let candidate = result
            .candidate
            .clone()
            .ok_or(ServiceError::ProfileNotApplicable(id))?;
        self.draft.configuration = candidate;
        self.draft.base_generation = self.observed.generation;
        self.draft.is_stale = false;
        Ok(result)
    }

    pub async fn apply_profile_automatically(
        &mut self,
        id: ProfileId,
    ) -> Result<TransactionId, ServiceError> {
        let result = self.match_profile(id)?;
        if !result.can_apply_automatically() || !self.overlay.supports_actions() {
            self.pending_profile_suggestion = Some(result);
            return Err(ServiceError::ProfileNotApplicable(id));
        }
        let name = self
            .recovery
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .map(|profile| profile.name.clone())
            .ok_or(ServiceError::ProfileNotFound(id))?;
        let candidate = result
            .candidate
            .ok_or(ServiceError::ProfileNotApplicable(id))?;
        let draft = ConfigurationDraft {
            base_generation: self.observed.generation,
            configuration: candidate,
            is_stale: false,
        };
        let transaction = self.apply_draft_from(draft, self.observed.clone()).await?;
        self.confirm_internal(false).await?;
        self.pending_profile_suggestion = None;
        let _ = self
            .overlay
            .show(OverlayRequest::ProfileApplied {
                profile: id,
                name,
                undo_available: self.recovery.history.len() > 1,
            })
            .await;
        Ok(transaction)
    }

    pub async fn restore_history(
        &mut self,
        index: usize,
        confirm_immediately: bool,
    ) -> Result<TransactionId, ServiceError> {
        let stored = self
            .recovery
            .history
            .get(index)
            .cloned()
            .ok_or(ServiceError::HistoryNotFound(index))?;
        let configuration = stored
            .resolve(&self.observed)
            .ok_or(ServiceError::HistoryNotFound(index))?;
        let draft = ConfigurationDraft {
            base_generation: self.observed.generation,
            configuration,
            is_stale: false,
        };
        let transaction = self.apply_draft_from(draft, self.observed.clone()).await?;
        if confirm_immediately {
            self.confirm_internal(false).await?;
        }
        Ok(transaction)
    }

    pub async fn undo_automatic_profile(&mut self) -> Result<TransactionId, ServiceError> {
        self.restore_history(1, true).await
    }

    pub async fn remember_current_configuration(
        &mut self,
        name: impl Into<String>,
    ) -> Result<ProfileId, ServiceError> {
        let _lease = self.begin_profile_update().await?;
        let name = name.into();
        let name = valid_profile_name(&name)?;
        if let Some(index) = self.recovery.profiles.iter().position(|profile| {
            profile.kind == ProfileKind::Learned
                && match_profile(profile, &self.observed).confidence == MatchConfidence::Exact
        }) {
            self.recovery.profiles[index].kind = ProfileKind::Manual;
            self.recovery.profiles[index].name = name;
            let id = self.recovery.profiles[index].id;
            self.store.save(self.recovery.clone()).await?;
            return Ok(id);
        }
        let id = self.allocate_profile_id();
        self.recovery.profiles.push(capture_profile(
            id.0,
            name,
            ProfileKind::Manual,
            &self.observed,
            &self.confirmed,
            AutomationAction::Ask,
        ));
        self.store.save(self.recovery.clone()).await?;
        Ok(id)
    }

    pub async fn rename_profile(
        &mut self,
        id: ProfileId,
        name: impl Into<String>,
    ) -> Result<(), ServiceError> {
        let _lease = self.begin_profile_update().await?;
        let name = name.into();
        let name = valid_profile_name(&name)?;
        let profile = self
            .recovery
            .profiles
            .iter_mut()
            .find(|profile| profile.id == id)
            .ok_or(ServiceError::ProfileNotFound(id))?;
        profile.name = name;
        self.store.save(self.recovery.clone()).await?;
        Ok(())
    }

    pub async fn duplicate_profile(
        &mut self,
        id: ProfileId,
        name: impl Into<String>,
    ) -> Result<ProfileId, ServiceError> {
        let _lease = self.begin_profile_update().await?;
        let name = name.into();
        let name = valid_profile_name(&name)?;
        let mut duplicate = self
            .recovery
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .cloned()
            .ok_or(ServiceError::ProfileNotFound(id))?;
        duplicate.id = self.allocate_profile_id();
        duplicate.name = name;
        duplicate.kind = ProfileKind::Manual;
        let duplicate_id = duplicate.id;
        self.recovery.profiles.push(duplicate);
        self.store.save(self.recovery.clone()).await?;
        Ok(duplicate_id)
    }

    pub async fn delete_profile(&mut self, id: ProfileId) -> Result<(), ServiceError> {
        let _lease = self.begin_profile_update().await?;
        let length = self.recovery.profiles.len();
        self.recovery.profiles.retain(|profile| profile.id != id);
        if self.recovery.profiles.len() == length {
            return Err(ServiceError::ProfileNotFound(id));
        }
        self.store.save(self.recovery.clone()).await?;
        Ok(())
    }

    pub fn export_profile(&self, id: ProfileId) -> Result<Vec<u8>, ServiceError> {
        let profile = self
            .recovery
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .ok_or(ServiceError::ProfileNotFound(id))?;
        Ok(export_profile_json(profile)?)
    }

    pub async fn import_profile(&mut self, bytes: &[u8]) -> Result<ProfileId, ServiceError> {
        let _lease = self.begin_profile_update().await?;
        let id = self.allocate_profile_id();
        let existing_names = self
            .recovery
            .profiles
            .iter()
            .map(|profile| profile.name.clone())
            .collect::<Vec<_>>();
        let profile = match import_profile_json(bytes, id.0, &existing_names) {
            Ok(profile) => profile,
            Err(error) => {
                self.recovery.next_profile_id = id.0;
                return Err(error.into());
            }
        };
        self.recovery.profiles.push(profile);
        self.store.save(self.recovery.clone()).await?;
        Ok(id)
    }

    async fn begin_profile_update(&mut self) -> Result<Box<dyn OperationLease>, ServiceError> {
        if !matches!(self.transaction, TransactionState::Idle) {
            return Err(ServiceError::TransactionActive);
        }
        let lease = self.store.acquire_operation().await?;
        self.recovery = self.store.load().await?;
        Ok(lease)
    }

    fn allocate_profile_id(&mut self) -> ProfileId {
        let id = ProfileId(self.recovery.next_profile_id.max(1));
        self.recovery.next_profile_id = id.0.saturating_add(1);
        id
    }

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
            if configuration_matches_snapshot(&rollback, &observed) {
                tracing::debug!(
                    generation = observed.generation.0,
                    "startup rollback already matches the compositor state"
                );
            } else {
                observed = backend
                    .restore(TransactionId(0), observed.generation, rollback.clone())
                    .await?;
            }
            confirmed = rollback.clone();
            recovery.last_confirmed = Some(StoredConfiguration::capture(&observed, &rollback));
            store.save(recovery.clone()).await?;
        }
        if let Some(last_confirmed) = recovery
            .last_confirmed
            .as_ref()
            .and_then(|stored| stored.resolve(&observed))
        {
            restore_hidden_output_settings(&observed, &mut confirmed, &last_confirmed);
        }
        let mut draft = ConfigurationDraft::from_snapshot(&observed);
        draft.configuration.clone_from(&confirmed);
        let topology_debounce_ms = recovery.preferences.topology_debounce_ms;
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
            operation_lease: None,
            topology_debouncer: TopologyDebouncer::new(topology_debounce_ms),
            pending_profile_suggestion: None,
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
        base_snapshot: ObservedSnapshot,
    ) -> Result<TransactionId, ServiceError> {
        if !matches!(self.transaction, TransactionState::Idle) {
            return Err(ServiceError::TransactionActive);
        }
        self.operation_lease = Some(self.store.acquire_operation().await?);
        let result = self.apply_draft_from_locked(draft, base_snapshot).await;
        if result.is_err() {
            self.operation_lease = None;
        }
        result
    }

    async fn apply_draft_from_locked(
        &mut self,
        draft: ConfigurationDraft,
        mut base_snapshot: ObservedSnapshot,
    ) -> Result<TransactionId, ServiceError> {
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
        let preflight_result = match self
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
        self.preserve_rollback_anchor(rollback_anchor, id, preflight_result)
            .await?;
        let Some(anchor) = rollback_anchor.as_ref() else {
            let error =
                BackendError::InvalidData("preflight transaction has no rollback state".into());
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
            mut candidate,
            rollback,
        } = self.transaction.clone()
        else {
            return Err(ServiceError::TransactionActive);
        };
        reconcile_activated_output_defaults(&rollback, &mut candidate, &applied_snapshot);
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
            tracing::debug!(?id, "display topology changed while applying configuration");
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
        preflight_result: TestResult,
    ) -> Result<(), ServiceError> {
        if rollback_anchor.is_none() {
            let mut configuration = DisplayConfiguration::from_snapshot(&preflight_result.baseline);
            restore_hidden_output_settings(
                &preflight_result.baseline,
                &mut configuration,
                &self.confirmed,
            );
            let stored = StoredConfiguration::capture(&preflight_result.baseline, &configuration);
            tracing::debug!(
                ?id,
                baseline_generation = preflight_result.baseline.generation.0,
                accepted_generation = preflight_result.accepted_generation.0,
                outputs = configuration.outputs.len(),
                "captured stable pre-apply display rollback"
            );
            *rollback_anchor = Some(RollbackAnchor {
                transaction: id,
                configuration,
                stored,
                baseline_generation: preflight_result.baseline.generation,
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
                    TransactionState::AwaitingConfirmation { id, .. } if topology_changed => {
                        tracing::debug!(
                            ?id,
                            "display topology changed while awaiting confirmation"
                        );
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
        self.confirm_internal(true).await
    }

    async fn confirm_internal(&mut self, learn: bool) -> Result<(), ServiceError> {
        let TransactionState::AwaitingConfirmation {
            candidate,
            rollback,
            ..
        } = self.transaction.clone()
        else {
            return Err(ServiceError::NotAwaitingConfirmation);
        };
        self.confirmed = candidate.clone();
        self.draft.base_generation = self.observed.generation;
        self.draft.configuration = candidate.clone();
        self.draft.is_stale = false;
        push_history(
            &mut self.recovery,
            StoredConfiguration::capture(&self.observed, &rollback),
        );
        push_history(
            &mut self.recovery,
            StoredConfiguration::capture(&self.observed, &candidate),
        );
        self.recovery.last_confirmed =
            Some(StoredConfiguration::capture(&self.observed, &candidate));
        self.recovery.pending_rollback = None;
        if learn {
            self.learn_confirmed_configuration();
        }
        self.store.save(self.recovery.clone()).await?;
        self.topology_debouncer.accept_confirmed(&self.observed);
        self.transaction = TransactionState::Idle;
        self.operation_lease = None;
        let _ = self.overlay.show(OverlayRequest::Dismiss).await;
        Ok(())
    }

    pub(crate) async fn confirm_from_notification(
        &mut self,
        transaction: TransactionId,
    ) -> Result<bool, ServiceError> {
        if self.transaction.awaiting_confirmation_id() != Some(transaction) {
            tracing::debug!(
                ?transaction,
                current = ?self.transaction.awaiting_confirmation_id(),
                "ignoring stale display confirmation notification"
            );
            return Ok(false);
        }
        tracing::debug!(
            ?transaction,
            "display confirmation accepted from notification"
        );
        self.confirm().await?;
        Ok(true)
    }

    fn learn_confirmed_configuration(&mut self) {
        if !self.recovery.preferences.learn_confirmed_configurations {
            return;
        }
        let existing = self.recovery.profiles.iter().position(|profile| {
            profile.kind == ProfileKind::Learned
                && match_profile(profile, &self.observed).confidence == MatchConfidence::Exact
        });
        if let Some(index) = existing {
            let current = &self.recovery.profiles[index];
            let mut updated = capture_profile(
                current.id.0,
                current.name.clone(),
                ProfileKind::Learned,
                &self.observed,
                &self.confirmed,
                current.action,
            );
            updated.triggers.clone_from(&current.triggers);
            self.recovery.profiles[index] = updated;
        } else {
            let id = self.allocate_profile_id();
            self.recovery.profiles.push(capture_profile(
                id.0,
                format!("Learned {}", id.0),
                ProfileKind::Learned,
                &self.observed,
                &self.confirmed,
                AutomationAction::Ask,
            ));
        }
    }

    pub async fn tick(&mut self) -> Result<(), ServiceError> {
        if let TransactionState::AwaitingConfirmation { id, deadline, .. } = self.transaction
            && self.clock.now() >= deadline
        {
            tracing::debug!(?id, "display confirmation timed out; reverting");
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
        let result = self.revert_inner().await;
        self.operation_lease = None;
        result
    }

    pub(crate) async fn revert_from_notification(
        &mut self,
        transaction: TransactionId,
    ) -> Result<bool, ServiceError> {
        if self.transaction.awaiting_confirmation_id() != Some(transaction) {
            tracing::debug!(
                ?transaction,
                current = ?self.transaction.awaiting_confirmation_id(),
                "ignoring stale display rollback notification"
            );
            return Ok(false);
        }
        tracing::debug!(?transaction, "display rollback requested from notification");
        self.revert().await?;
        Ok(true)
    }

    async fn revert_inner(&mut self) -> Result<(), ServiceError> {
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
        if matches!(self.transaction, TransactionState::Idle)
            && let Some(event) = self
                .topology_debouncer
                .observe(&self.observed, self.clock.now().0)
        {
            self.evaluate_topology_event(event).await?;
        }
        Ok(())
    }

    async fn evaluate_topology_event(&mut self, event: TopologyEvent) -> Result<(), ServiceError> {
        let mut matches = self
            .recovery
            .profiles
            .iter()
            .filter(|profile| profile_matches_event(profile, event))
            .filter(|profile| profile.action != AutomationAction::DoNothing)
            .map(|profile| {
                (
                    profile.id,
                    profile.name.clone(),
                    match_profile(profile, &self.observed),
                )
            })
            .collect::<Vec<_>>();
        matches.sort_by(|left, right| {
            confidence_rank(right.2.confidence)
                .cmp(&confidence_rank(left.2.confidence))
                .then_with(|| right.2.score.cmp(&left.2.score))
                .then_with(|| left.0.cmp(&right.0))
        });
        let Some((id, name, result)) = matches.into_iter().next() else {
            self.pending_profile_suggestion = None;
            return Ok(());
        };
        let action = self
            .recovery
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .map_or(AutomationAction::DoNothing, |profile| profile.action);
        if action == AutomationAction::ApplyAutomatically
            && result.can_apply_automatically()
            && self.overlay.supports_actions()
        {
            tracing::debug!(
                ?id,
                ?event,
                "applying matched display profile automatically"
            );
            self.apply_profile_automatically(id).await?;
        } else {
            self.pending_profile_suggestion = Some(result);
            let _ = self
                .overlay
                .show(OverlayRequest::ProfileSuggested { profile: id, name })
                .await;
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

fn valid_profile_name(name: &str) -> Result<String, ServiceError> {
    let name = name.trim();
    if name.is_empty() {
        Err(ServiceError::InvalidProfile(
            "profile name cannot be empty".into(),
        ))
    } else {
        Ok(name.to_owned())
    }
}

fn profile_matches_event(profile: &DisplayProfile, event: TopologyEvent) -> bool {
    profile
        .triggers
        .contains(&AutomationTrigger::AnyTopologyChange)
        || profile.triggers.contains(&match event {
            TopologyEvent::StableStartup => AutomationTrigger::StableStartup,
            TopologyEvent::Connected => AutomationTrigger::Connected,
            TopologyEvent::Disconnected => AutomationTrigger::Disconnected,
            TopologyEvent::DockConnected => AutomationTrigger::DockConnected,
            TopologyEvent::DockDisconnected => AutomationTrigger::DockDisconnected,
            TopologyEvent::Changed => AutomationTrigger::AnyTopologyChange,
        })
}

const fn confidence_rank(confidence: MatchConfidence) -> u8 {
    match confidence {
        MatchConfidence::Exact => 3,
        MatchConfidence::Adaptable => 2,
        MatchConfidence::Ambiguous => 1,
        MatchConfidence::Insufficient => 0,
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

fn restore_hidden_output_settings(
    snapshot: &ObservedSnapshot,
    configuration: &mut DisplayConfiguration,
    last_confirmed: &DisplayConfiguration,
) {
    for (&id, current) in &mut configuration.outputs {
        let Some(previous) = last_confirmed.outputs.get(&id) else {
            continue;
        };
        if previous.enabled != current.enabled
            || previous.mirror_of != current.mirror_of
            || (current.enabled && current.mirror_of.is_none())
        {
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

    #[test]
    fn apply_normalization_keeps_a_disabled_output_in_its_visual_slot() {
        let mut observed = snapshot(3);
        observed.outputs.get_mut(&OutputId(1)).unwrap().position =
            crate::domain::Point { x: -1_920, y: 0 };
        observed.outputs.get_mut(&OutputId(3)).unwrap().position =
            crate::domain::Point { x: 0, y: 0 };
        observed.outputs.get_mut(&OutputId(2)).unwrap().position =
            crate::domain::Point { x: 1_920, y: 0 };
        let mut configuration = DisplayConfiguration::from_snapshot(&observed);
        configuration.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;

        normalize_for_apply(&observed, &mut configuration);

        assert_eq!(
            configuration.outputs[&OutputId(1)].position,
            crate::domain::Point { x: 0, y: 0 }
        );
        assert_eq!(
            configuration.outputs[&OutputId(3)].position,
            crate::domain::Point { x: 1_920, y: 0 }
        );
        assert_eq!(
            configuration.outputs[&OutputId(2)].position,
            crate::domain::Point { x: 3_840, y: 0 }
        );
    }

    #[tokio::test]
    async fn confirmed_manual_enablement_change_does_not_trigger_profile_automation() {
        let backend = Arc::new(MockBackend::new(2));
        let clock = Arc::new(FakeClock::default());
        let mut service = DisplayService::new(
            backend,
            Arc::new(MemoryConfigurationStore::default()),
            clock.clone(),
            Arc::new(ActionableOverlay),
        )
        .await
        .unwrap();
        service.refresh().await.unwrap();
        clock.advance(Duration::from_millis(1_500));
        service.refresh().await.unwrap();

        let profile = service
            .remember_current_configuration("Both enabled")
            .await
            .unwrap();
        service
            .set_profile_action(profile, AutomationAction::ApplyAutomatically)
            .await
            .unwrap();
        service
            .set_profile_trigger(profile, AutomationTrigger::AnyTopologyChange, true)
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
        service.confirm().await.unwrap();
        service.refresh().await.unwrap();
        clock.advance(Duration::from_millis(1_500));
        service.refresh().await.unwrap();

        assert!(!service.observed.outputs[&OutputId(2)].enabled);
        assert!(matches!(service.transaction, TransactionState::Idle));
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

        restore_hidden_output_settings(&observed, &mut current, &resolved);

        let restored = &current.outputs[&OutputId(2)];
        assert_eq!(restored.mode, target_before_mirroring.mode);
        assert_eq!(restored.position, target_before_mirroring.position);
        assert_eq!(restored.scale, target_before_mirroring.scale);
        assert_eq!(restored.transform, target_before_mirroring.transform);
        assert_eq!(restored.mirror_of, Some(OutputId(1)));
    }

    #[test]
    fn restores_settings_hidden_for_a_confirmed_disabled_output() {
        let mut observed = snapshot(2);
        let mut confirmed = DisplayConfiguration::from_snapshot(&observed);
        let target = confirmed.outputs.get_mut(&OutputId(2)).unwrap();
        target.enabled = false;
        target.mode = Some(crate::domain::ModeId(2));
        target.position = crate::domain::Point { x: 3_840, y: 240 };
        target.scale = crate::domain::Scale::new(1_250).unwrap();
        target.transform = crate::domain::Transform::Rotate90;
        let expected = target.clone();

        let hidden = observed.outputs.get_mut(&OutputId(2)).unwrap();
        hidden.enabled = false;
        hidden.current_mode = None;
        hidden.position = crate::domain::Point { x: 0, y: 0 };
        hidden.scale = crate::domain::Scale::default();
        hidden.transform = crate::domain::Transform::Normal;
        let mut current = DisplayConfiguration::from_snapshot(&observed);

        restore_hidden_output_settings(&observed, &mut current, &confirmed);

        let restored = &current.outputs[&OutputId(2)];
        assert!(!restored.enabled);
        assert_eq!(restored.mode, expected.mode);
        assert_eq!(restored.position, expected.position);
        assert_eq!(restored.scale, expected.scale);
        assert_eq!(restored.transform, expected.transform);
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
                ..RecoveryState::default()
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
                ..RecoveryState::default()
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
    async fn startup_clears_an_already_satisfied_pending_rollback_without_restoring() {
        let backend = Arc::new(MockBackend::new(2));
        let initial = backend.snapshot().await.unwrap();
        let current = DisplayConfiguration::from_snapshot(&initial);
        let store = Arc::new(MemoryConfigurationStore::default());
        store
            .save(RecoveryState {
                last_confirmed: Some(StoredConfiguration::capture(&initial, &current)),
                pending_rollback: Some(StoredConfiguration::capture(&initial, &current)),
                ..RecoveryState::default()
            })
            .await
            .unwrap();
        backend
            .reject_next(BackendError::Rejected(
                "restore must not be submitted".into(),
            ))
            .await;

        let service = DisplayService::new(
            backend,
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .expect("an already satisfied rollback must not call the backend");

        assert_eq!(service.confirmed, current);
        assert!(store.load().await.unwrap().pending_rollback.is_none());
    }

    #[tokio::test]
    async fn startup_ignores_saved_physical_differences_for_a_disabled_output() {
        let backend = Arc::new(MockBackend::new(2));
        let initial = backend.snapshot().await.unwrap();
        let mut disabled = DisplayConfiguration::from_snapshot(&initial);
        disabled.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        let disabled_snapshot = backend
            .apply(TransactionId(99), initial.generation, disabled)
            .await
            .unwrap();
        let mut rollback = DisplayConfiguration::from_snapshot(&disabled_snapshot);
        let saved = rollback.outputs.get_mut(&OutputId(2)).unwrap();
        saved.mode = Some(crate::domain::ModeId(2));
        saved.position = crate::domain::Point { x: 3_840, y: 200 };
        saved.scale = crate::domain::Scale::new(1_250).unwrap();
        saved.transform = crate::domain::Transform::Rotate90;
        let store = Arc::new(MemoryConfigurationStore::default());
        store
            .save(RecoveryState {
                pending_rollback: Some(StoredConfiguration::capture(&disabled_snapshot, &rollback)),
                ..RecoveryState::default()
            })
            .await
            .unwrap();
        backend
            .reject_next(BackendError::Rejected(
                "disabled saved properties must not trigger restore".into(),
            ))
            .await;

        let service = DisplayService::new(
            backend,
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .expect("disabled physical properties are not observable");

        assert_eq!(service.confirmed, rollback);
        assert!(store.load().await.unwrap().pending_rollback.is_none());
    }

    #[tokio::test]
    async fn startup_does_not_skip_a_primary_only_rollback() {
        let backend = Arc::new(MockBackend::new(2));
        let initial = backend.snapshot().await.unwrap();
        let mut rollback = DisplayConfiguration::from_snapshot(&initial);
        rollback.xwayland_primary = Some(OutputId(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        store
            .save(RecoveryState {
                pending_rollback: Some(StoredConfiguration::capture(&initial, &rollback)),
                ..RecoveryState::default()
            })
            .await
            .unwrap();
        backend
            .reject_next(BackendError::Rejected("expected restore".into()))
            .await;

        let result = DisplayService::new(
            backend,
            store,
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await;

        assert!(matches!(
            result,
            Err(ServiceError::Backend(BackendError::Rejected(message)))
                if message == "expected restore"
        ));
    }

    #[tokio::test]
    async fn startup_applies_and_clears_a_primary_only_rollback() {
        let backend = Arc::new(MockBackend::new(2));
        let initial = backend.snapshot().await.unwrap();
        let mut rollback = DisplayConfiguration::from_snapshot(&initial);
        rollback.xwayland_primary = Some(OutputId(2));
        let store = Arc::new(MemoryConfigurationStore::default());
        store
            .save(RecoveryState {
                pending_rollback: Some(StoredConfiguration::capture(&initial, &rollback)),
                ..RecoveryState::default()
            })
            .await
            .unwrap();

        let service = DisplayService::new(
            backend,
            store.clone(),
            Arc::new(FakeClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .unwrap();

        assert_eq!(service.confirmed.xwayland_primary, Some(OutputId(2)));
        assert_eq!(
            service
                .observed
                .outputs
                .iter()
                .find_map(|(&id, output)| output.is_xwayland_primary.then_some(id)),
            Some(OutputId(2))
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
        assert_eq!(
            service.apply_draft().await.unwrap(),
            TransactionId(2),
            "Extend must apply in the existing transaction"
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
    async fn display_preflight_never_mutates_observed_state() {
        let backend = MockBackend::new(2);
        let baseline = backend.snapshot().await.unwrap();
        let mut candidate = DisplayConfiguration::from_snapshot(&baseline);
        let output = candidate.outputs.get_mut(&OutputId(2)).unwrap();
        output.mode = Some(crate::domain::ModeId(2));
        output.position = crate::domain::Point { x: -1_920, y: 40 };
        output.scale = crate::domain::Scale::new(1_250).unwrap();
        output.transform = crate::domain::Transform::Rotate90;

        let result = backend
            .test(TransactionId(1), baseline.generation, candidate)
            .await
            .unwrap();

        assert_eq!(result.baseline, baseline);
        assert_eq!(result.accepted_generation, baseline.generation);
        assert_eq!(backend.snapshot().await.unwrap(), baseline);
    }

    #[tokio::test]
    async fn revert_preserves_the_preflight_baseline() {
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
        assert_eq!(
            service.apply_draft().await.unwrap(),
            TransactionId(1),
            "the candidate must apply without replacing the transaction"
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
    async fn enablement_change_keeps_the_preflight_state_as_rollback() {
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
            .enabled = false;
        service.apply_draft().await.unwrap();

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
    async fn stale_notification_cannot_revert_a_newer_display_transaction() {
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

        let current = service.apply_draft().await.unwrap();

        assert!(
            !service
                .revert_from_notification(TransactionId(current.0.saturating_add(1)))
                .await
                .unwrap()
        );
        assert!(!backend.snapshot().await.unwrap().outputs[&OutputId(2)].enabled);
        assert_eq!(
            service.transaction.awaiting_confirmation_id(),
            Some(current)
        );
        assert!(service.revert_from_notification(current).await.unwrap());
        assert!(backend.snapshot().await.unwrap().outputs[&OutputId(2)].enabled);
    }

    #[tokio::test]
    async fn activation_confirms_the_compositors_defaults_and_reverts_to_disabled() {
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
        service.confirm().await.unwrap();
        let disabled = service.draft.configuration.clone();

        let configure_activation = |service: &mut DisplayService| {
            let output = service
                .draft
                .configuration
                .outputs
                .get_mut(&OutputId(2))
                .unwrap();
            output.enabled = true;
            output.mode = Some(crate::domain::ModeId(2));
            output.position = crate::domain::Point { x: 3_840, y: 200 };
            output.scale = crate::domain::Scale::new(1_250).unwrap();
            output.transform = crate::domain::Transform::Rotate90;
        };

        configure_activation(&mut service);
        backend
            .use_compositor_defaults_for_activation_next_apply()
            .await;
        service.apply_draft().await.unwrap();
        let TransactionState::AwaitingConfirmation { candidate, .. } = &service.transaction else {
            panic!("activation must await confirmation");
        };
        let activated = &candidate.outputs[&OutputId(2)];
        assert_eq!(activated.mode, Some(crate::domain::ModeId(1)));
        assert_eq!(activated.position, crate::domain::Point { x: 1_920, y: 0 });
        assert_eq!(activated.scale, crate::domain::Scale::default());
        assert_eq!(activated.transform, crate::domain::Transform::Normal);
        service.revert().await.unwrap();
        assert_eq!(service.draft.configuration, disabled);

        configure_activation(&mut service);
        backend
            .use_compositor_defaults_for_activation_next_apply()
            .await;
        service.apply_draft().await.unwrap();
        service.confirm().await.unwrap();

        let observed = backend.snapshot().await.unwrap();
        assert!(configuration_matches_snapshot(
            &service.draft.configuration,
            &observed
        ));
        assert_eq!(
            service.recovery.last_confirmed,
            Some(StoredConfiguration::capture(
                &observed,
                &service.draft.configuration
            ))
        );
        assert!(store.load().await.unwrap().pending_rollback.is_none());
    }

    #[tokio::test]
    async fn timeout_preserves_the_preflight_baseline() {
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
