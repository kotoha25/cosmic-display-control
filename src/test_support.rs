// SPDX-License-Identifier: MPL-2.0

//! Deterministic display fixtures and a controllable backend.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{Mutex, broadcast};

use crate::backend::{
    BackendError, BackendEvent, OutputBackend, TestResult, effective_generation,
    outputs_leaving_mirror, remember_snapshot, tested_candidate_snapshot,
};
use crate::domain::{
    Capability, DisplayConfiguration, DisplayMode, GlobalCapabilities, HardwareIdentity, ModeId,
    ObservedOutput, ObservedSnapshot, OutputCapabilities, OutputId, OutputKind, PixelSize, Point,
    Scale, SnapshotGeneration, TransactionId, Transform,
};

#[must_use]
pub fn snapshot(count: usize) -> ObservedSnapshot {
    let count = count.clamp(1, 4);
    let mut outputs = BTreeMap::new();
    let mut x = 0;
    for index in 0..count {
        let id = OutputId(index as u64 + 1);
        let internal = index == 0;
        let modes = vec![
            DisplayMode {
                id: ModeId(1),
                size: PixelSize {
                    width: 1_920,
                    height: 1_080,
                },
                refresh_millihz: 60_000,
                preferred: !internal,
            },
            DisplayMode {
                id: ModeId(2),
                size: PixelSize {
                    width: 2_560,
                    height: 1_440,
                },
                refresh_millihz: 60_000,
                preferred: internal,
            },
        ];
        outputs.insert(
            id,
            ObservedOutput {
                id,
                identity: HardwareIdentity {
                    connector: if internal {
                        "eDP-1".into()
                    } else {
                        format!("DP-{index}")
                    },
                    make: Some(if internal { "BOE" } else { "Acme" }.into()),
                    model: Some(format!("Fixture {}", index + 1)),
                    serial: Some(format!("FIXTURE-{}", index + 1)),
                },
                display_name: if internal {
                    "Built-in display".into()
                } else {
                    format!("External display {index}")
                },
                kind: if internal {
                    OutputKind::Internal
                } else {
                    OutputKind::External
                },
                kind_is_inferred: false,
                modes,
                enabled: true,
                current_mode: Some(ModeId(1)),
                position: Point { x, y: 0 },
                scale: Scale::ONE,
                transform: Transform::Normal,
                mirroring: None,
                is_xwayland_primary: index == 0,
                capabilities: OutputCapabilities {
                    configuration: Capability::Supported(()),
                    fractional_scale: Capability::Supported(()),
                    explicit_mirroring: Capability::Supported(()),
                },
            },
        );
        x += 1_920;
    }
    ObservedSnapshot {
        generation: SnapshotGeneration(1),
        outputs,
        capabilities: GlobalCapabilities {
            output_management: Capability::Supported(()),
            test_configuration: Capability::Supported(()),
            explicit_mirroring: Capability::Supported(()),
            xwayland_primary: Capability::Supported(()),
            identification_overlay: Capability::Supported(()),
        },
    }
}

pub struct MockBackend {
    snapshot: Arc<Mutex<ObservedSnapshot>>,
    snapshot_history: Arc<Mutex<VecDeque<ObservedSnapshot>>>,
    events: broadcast::Sender<BackendEvent>,
    reject_snapshot_next: Arc<Mutex<Option<BackendError>>>,
    reject_next: Arc<Mutex<VecDeque<BackendError>>>,
    reject_apply_next: Arc<Mutex<Option<BackendError>>>,
    advance_equivalent_generation_after_test: Arc<Mutex<bool>>,
    expose_tested_configuration_after_test: Arc<Mutex<bool>>,
    misreport_unchanged_next_apply: Arc<Mutex<bool>>,
    hide_mirror_target_properties_next_apply: Arc<Mutex<bool>>,
}

impl MockBackend {
    #[must_use]
    pub fn new(outputs: usize) -> Self {
        let (events, _) = broadcast::channel(64);
        let initial_snapshot = snapshot(outputs);
        let snapshot_history = VecDeque::from([initial_snapshot.clone()]);
        Self {
            snapshot: Arc::new(Mutex::new(initial_snapshot)),
            snapshot_history: Arc::new(Mutex::new(snapshot_history)),
            events,
            reject_snapshot_next: Arc::new(Mutex::new(None)),
            reject_next: Arc::new(Mutex::new(VecDeque::new())),
            reject_apply_next: Arc::new(Mutex::new(None)),
            advance_equivalent_generation_after_test: Arc::new(Mutex::new(false)),
            expose_tested_configuration_after_test: Arc::new(Mutex::new(false)),
            misreport_unchanged_next_apply: Arc::new(Mutex::new(false)),
            hide_mirror_target_properties_next_apply: Arc::new(Mutex::new(false)),
        }
    }

    pub async fn reject_snapshot_next(&self, error: BackendError) {
        *self.reject_snapshot_next.lock().await = Some(error);
    }

    pub async fn reject_next(&self, error: BackendError) {
        self.reject_next.lock().await.push_back(error);
    }

    pub async fn reject_next_attempts(&self, error: BackendError, attempts: usize) {
        self.reject_next
            .lock()
            .await
            .extend(std::iter::repeat_n(error, attempts));
    }

    pub async fn reject_apply_next(&self, error: BackendError) {
        *self.reject_apply_next.lock().await = Some(error);
    }

    pub async fn advance_equivalent_generation_after_test(&self) {
        *self.advance_equivalent_generation_after_test.lock().await = true;
    }

    /// Simulate a compositor that publishes the tested candidate before the
    /// subsequent apply, invalidating the apply's original generation.
    pub async fn expose_tested_configuration_after_test(&self) {
        *self.expose_tested_configuration_after_test.lock().await = true;
    }

    pub async fn misreport_unchanged_next_apply(&self) {
        *self.misreport_unchanged_next_apply.lock().await = true;
    }

    pub async fn hide_mirror_target_properties_next_apply(&self) {
        *self.hide_mirror_target_properties_next_apply.lock().await = true;
    }

    pub async fn hotplug(&self, outputs: usize) {
        let mut next = snapshot(outputs);
        let mut current = self.snapshot.lock().await;
        next.generation.0 = current.generation.0.saturating_add(1);
        *current = next.clone();
        remember_snapshot(&mut *self.snapshot_history.lock().await, next.clone());
        let _ = self.events.send(BackendEvent::Snapshot(next));
    }

    async fn maybe_reject(&self) -> Result<(), BackendError> {
        if let Some(error) = self.reject_next.lock().await.pop_front() {
            Err(error)
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl OutputBackend for MockBackend {
    async fn snapshot(&self) -> Result<ObservedSnapshot, BackendError> {
        if let Some(error) = self.reject_snapshot_next.lock().await.take() {
            return Err(error);
        }
        Ok(self.snapshot.lock().await.clone())
    }

    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.events.subscribe()
    }

    async fn test(
        &self,
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
    ) -> Result<TestResult, BackendError> {
        self.maybe_reject().await?;
        let mut current = self.snapshot.lock().await;
        let effective_generation = effective_generation(
            generation,
            current.generation,
            &*self.snapshot_history.lock().await,
        )
        .map_err(|_| BackendError::StaleGeneration)?;
        let baseline = current.clone();
        let skips_compositor_test = !outputs_leaving_mirror(&baseline, &configuration).is_empty();
        let _ = self.events.send(BackendEvent::TestSucceeded {
            transaction,
            generation: effective_generation,
        });
        if std::mem::take(&mut *self.advance_equivalent_generation_after_test.lock().await) {
            let mut next = current.clone();
            next.generation.0 = next.generation.0.saturating_add(1);
            drop(current);
            *self.snapshot.lock().await = next.clone();
            remember_snapshot(&mut *self.snapshot_history.lock().await, next.clone());
            let _ = self.events.send(BackendEvent::Snapshot(next));
        } else if std::mem::take(&mut *self.expose_tested_configuration_after_test.lock().await)
            && !skips_compositor_test
        {
            for (&id, configured) in &configuration.outputs {
                if let Some(output) = current.outputs.get_mut(&id) {
                    output.enabled = configured.enabled;
                    output.current_mode = configured.mode;
                    output.position = configured.position;
                    output.scale = configured.scale;
                    output.transform = configured.transform;
                    output.mirroring = configured.mirror_of;
                    output.is_xwayland_primary = configuration.xwayland_primary == Some(id);
                }
            }
            current.generation.0 = current.generation.0.saturating_add(1);
            let next = current.clone();
            drop(current);
            remember_snapshot(&mut *self.snapshot_history.lock().await, next.clone());
            let _ = self.events.send(BackendEvent::Snapshot(next));
        }
        Ok(TestResult {
            baseline,
            accepted_generation: effective_generation,
        })
    }

    async fn apply(
        &self,
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
    ) -> Result<ObservedSnapshot, BackendError> {
        self.maybe_reject().await?;
        if let Some(error) = self.reject_apply_next.lock().await.take() {
            return Err(error);
        }
        let mut current = self.snapshot.lock().await;
        let history = self.snapshot_history.lock().await;
        match effective_generation(generation, current.generation, &history) {
            Ok(_) => {}
            Err(crate::backend::GenerationMismatch::StateChanged) => {
                tested_candidate_snapshot(generation, current.generation, &history, &configuration)
                    .map_err(|_| BackendError::StaleGeneration)?;
            }
            Err(crate::backend::GenerationMismatch::UnknownGeneration) => {
                return Err(BackendError::StaleGeneration);
            }
        }
        drop(history);
        if std::mem::take(&mut *self.misreport_unchanged_next_apply.lock().await) {
            return Ok(current.clone());
        }
        let hide_mirror_target_properties =
            std::mem::take(&mut *self.hide_mirror_target_properties_next_apply.lock().await);
        for (&id, configured) in &configuration.outputs {
            let mirror_source_position = configured
                .mirror_of
                .and_then(|source| current.outputs.get(&source))
                .map(|source| source.position);
            if let Some(output) = current.outputs.get_mut(&id) {
                output.enabled = configured.enabled;
                output.current_mode =
                    if hide_mirror_target_properties && configured.mirror_of.is_some() {
                        None
                    } else {
                        configured.mode
                    };
                output.position = if hide_mirror_target_properties {
                    mirror_source_position.unwrap_or(configured.position)
                } else {
                    configured.position
                };
                output.scale = configured.scale;
                output.transform = configured.transform;
                output.mirroring = configured.mirror_of;
                output.is_xwayland_primary = configuration.xwayland_primary == Some(id);
            }
        }
        current.generation.0 = current.generation.0.saturating_add(1);
        let snapshot = current.clone();
        remember_snapshot(&mut *self.snapshot_history.lock().await, snapshot.clone());
        let _ = self.events.send(BackendEvent::ApplyAccepted {
            transaction,
            generation: snapshot.generation,
        });
        let _ = self.events.send(BackendEvent::Snapshot(snapshot.clone()));
        Ok(snapshot)
    }
}
