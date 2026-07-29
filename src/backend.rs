// SPDX-License-Identifier: MPL-2.0

//! Replaceable display backend contracts and the Wayland adapter.
// Protocol mapping is deliberately explicit. Bounds are checked before the
// narrow casts, and Wayland ObjectId is used only as a short-lived lookup key.
#![allow(
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::mutable_key_type,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::unnecessary_wraps,
    clippy::if_not_else
)]

use std::collections::VecDeque;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};

use crate::domain::{
    DisplayConfiguration, ObservedSnapshot, SnapshotGeneration, TransactionId,
    configuration_matches_snapshot,
};

pub(crate) const SNAPSHOT_HISTORY_LIMIT: usize = 8;
const WAYLAND_TRANSACTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    #[error("display output management is unsupported")]
    Unsupported,
    #[error("the display backend is unavailable: {0}")]
    Unavailable(String),
    #[error("the compositor rejected the configuration: {0}")]
    Rejected(String),
    #[error("the configuration was based on stale output state")]
    StaleGeneration,
    #[error("the backend connection was lost")]
    Disconnected,
    #[error("the compositor did not confirm the display configuration in time")]
    Timeout,
    #[error("invalid backend data: {0}")]
    InvalidData(String),
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    Snapshot(ObservedSnapshot),
    TestSucceeded {
        transaction: TransactionId,
        generation: SnapshotGeneration,
    },
    ApplyAccepted {
        transaction: TransactionId,
        generation: SnapshotGeneration,
    },
    Rejected {
        transaction: TransactionId,
        error: BackendError,
    },
    Disconnected,
}

/// Result of a compositor configuration test.
///
/// `baseline` is the effective compositor snapshot from immediately before the
/// test request was submitted. It remains the authoritative rollback source
/// even if the compositor emits transient state while processing the test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestResult {
    pub baseline: ObservedSnapshot,
    pub accepted_generation: SnapshotGeneration,
}

#[async_trait]
pub trait OutputBackend: Send + Sync {
    async fn snapshot(&self) -> Result<ObservedSnapshot, BackendError>;

    fn subscribe(&self) -> broadcast::Receiver<BackendEvent>;

    async fn test(
        &self,
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
    ) -> Result<TestResult, BackendError>;

    async fn apply(
        &self,
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
    ) -> Result<ObservedSnapshot, BackendError>;

    async fn restore(
        &self,
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
    ) -> Result<ObservedSnapshot, BackendError> {
        self.apply(transaction, generation, configuration).await
    }
}

enum WaylandCommand {
    Test {
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
        reply: oneshot::Sender<Result<TestResult, BackendError>>,
    },
    Apply {
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
        reply: oneshot::Sender<Result<ObservedSnapshot, BackendError>>,
    },
    Restore {
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
        reply: oneshot::Sender<Result<ObservedSnapshot, BackendError>>,
    },
}

#[derive(Debug, Clone, Copy)]
enum WaylandOperation {
    Test,
    Apply,
    Restore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GenerationMismatch {
    UnknownGeneration,
    StateChanged,
}

pub(crate) fn remember_snapshot(
    history: &mut VecDeque<ObservedSnapshot>,
    snapshot: ObservedSnapshot,
) {
    if history
        .back()
        .is_some_and(|known| known.generation == snapshot.generation)
    {
        history.pop_back();
    }
    history.push_back(snapshot);
    while history.len() > SNAPSHOT_HISTORY_LIMIT {
        history.pop_front();
    }
}

pub(crate) fn effective_generation(
    requested: SnapshotGeneration,
    current: SnapshotGeneration,
    history: &VecDeque<ObservedSnapshot>,
) -> Result<SnapshotGeneration, GenerationMismatch> {
    if requested == current {
        return Ok(current);
    }
    let requested_snapshot = history
        .iter()
        .find(|snapshot| snapshot.generation == requested)
        .ok_or(GenerationMismatch::UnknownGeneration)?;
    let current_snapshot = history
        .iter()
        .rev()
        .find(|snapshot| snapshot.generation == current)
        .ok_or(GenerationMismatch::UnknownGeneration)?;
    if requested_snapshot.outputs == current_snapshot.outputs
        && requested_snapshot.capabilities == current_snapshot.capabilities
    {
        Ok(current)
    } else {
        Err(GenerationMismatch::StateChanged)
    }
}

fn snapshots_have_same_protocol_inventory(
    baseline: &ObservedSnapshot,
    current: &ObservedSnapshot,
) -> bool {
    baseline.capabilities == current.capabilities
        && baseline.outputs.len() == current.outputs.len()
        && baseline.outputs.iter().all(|(id, baseline_output)| {
            current.outputs.get(id).is_some_and(|current_output| {
                baseline_output.id == current_output.id
                    && baseline_output.identity == current_output.identity
                    && baseline_output.display_name == current_output.display_name
                    && baseline_output.kind == current_output.kind
                    && baseline_output.kind_is_inferred == current_output.kind_is_inferred
                    && baseline_output.modes == current_output.modes
                    && baseline_output.capabilities == current_output.capabilities
            })
        })
}

pub(crate) fn tested_candidate_snapshot(
    requested: SnapshotGeneration,
    current: SnapshotGeneration,
    history: &VecDeque<ObservedSnapshot>,
    candidate: &DisplayConfiguration,
) -> Result<ObservedSnapshot, GenerationMismatch> {
    let baseline_snapshot = history
        .iter()
        .find(|snapshot| snapshot.generation == requested)
        .ok_or(GenerationMismatch::UnknownGeneration)?;
    let current_snapshot = history
        .iter()
        .rev()
        .find(|snapshot| snapshot.generation == current)
        .ok_or(GenerationMismatch::UnknownGeneration)?;
    if snapshots_have_same_protocol_inventory(baseline_snapshot, current_snapshot)
        && configuration_matches_snapshot(candidate, current_snapshot)
    {
        Ok(current_snapshot.clone())
    } else {
        Err(GenerationMismatch::StateChanged)
    }
}

struct PendingWaylandOperation {
    transaction: TransactionId,
    generation: SnapshotGeneration,
    operation: WaylandOperation,
    xwayland_primary: Option<crate::domain::OutputId>,
    expected_configuration: DisplayConfiguration,
    baseline_snapshot: ObservedSnapshot,
    reply: PendingWaylandReply,
    phase: PendingWaylandPhase,
    protocol_succeeded: bool,
    observed_snapshot: Option<ObservedSnapshot>,
    deadline: tokio::time::Instant,
}

enum PendingWaylandPhase {
    Standard,
    Unmirroring {
        outputs: std::collections::BTreeSet<crate::domain::OutputId>,
        transition_snapshot: Option<ObservedSnapshot>,
    },
}

enum PendingWaylandReply {
    Test(oneshot::Sender<Result<TestResult, BackendError>>),
    Apply(oneshot::Sender<Result<ObservedSnapshot, BackendError>>),
}

impl PendingWaylandReply {
    fn send_error(self, error: BackendError) {
        match self {
            Self::Test(reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Apply(reply) => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

impl PendingWaylandOperation {
    fn phase_name(&self) -> &'static str {
        match &self.phase {
            PendingWaylandPhase::Standard => "standard",
            PendingWaylandPhase::Unmirroring { .. } => "unmirroring",
        }
    }

    fn is_ready(&self) -> bool {
        matches!(self.phase, PendingWaylandPhase::Standard)
            && self.protocol_succeeded
            && (matches!(self.operation, WaylandOperation::Test)
                || self.observed_snapshot.is_some())
    }

    fn observe_snapshot(&mut self, snapshot: ObservedSnapshot) {
        match &mut self.phase {
            PendingWaylandPhase::Unmirroring {
                outputs,
                transition_snapshot,
            } if outputs.iter().all(|id| {
                snapshot
                    .outputs
                    .get(id)
                    .is_some_and(|output| output.enabled && output.mirroring.is_none())
            }) =>
            {
                *transition_snapshot = Some(snapshot);
            }
            PendingWaylandPhase::Standard
                if matches!(
                    self.operation,
                    WaylandOperation::Apply | WaylandOperation::Restore
                ) && configuration_matches_snapshot(&self.expected_configuration, &snapshot) =>
            {
                self.observed_snapshot = Some(snapshot);
            }
            _ => {}
        }
    }
}

/// A non-blocking Wayland backend handle.
///
/// The protocol context is owned by one worker task. This handle never exposes
/// generated Wayland objects to the application or domain layers.
pub struct WaylandBackend {
    snapshot: Arc<Mutex<Result<ObservedSnapshot, BackendError>>>,
    events: broadcast::Sender<BackendEvent>,
    commands: mpsc::Sender<WaylandCommand>,
}

impl WaylandBackend {
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        let (events, _) = broadcast::channel(32);
        let (commands, mut receiver) = mpsc::channel(8);
        let error = BackendError::Unavailable(reason.into());
        let snapshot = Arc::new(Mutex::new(Err(error.clone())));
        tokio::spawn(async move {
            while let Some(command) = receiver.recv().await {
                match command {
                    WaylandCommand::Test { reply, .. } => {
                        let _ = reply.send(Err(error.clone()));
                    }
                    WaylandCommand::Apply { reply, .. } | WaylandCommand::Restore { reply, .. } => {
                        let _ = reply.send(Err(error.clone()));
                    }
                }
            }
        });
        Self {
            snapshot,
            events,
            commands,
        }
    }

    /// Connect to the compositor and start the protocol worker.
    ///
    /// # Errors
    ///
    /// Returns a structured connection error when no Wayland session exists.
    pub async fn connect() -> Result<Self, BackendError> {
        let (events, _) = broadcast::channel(32);
        let (commands, receiver) = mpsc::channel(8);
        let snapshot = Arc::new(Mutex::new(Err(BackendError::Unavailable(
            "output discovery is starting".into(),
        ))));
        let worker_snapshot = Arc::clone(&snapshot);
        let worker_events = events.clone();
        tokio::task::spawn_blocking(move || {
            run_wayland_worker(worker_snapshot, worker_events, receiver);
        });
        // The worker performs blocking initial Wayland roundtrips. Give it a
        // bounded opportunity to publish the first coherent snapshot.
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            if snapshot.lock().await.is_ok() {
                return Ok(Self {
                    snapshot,
                    events,
                    commands,
                });
            }
        }
        let error = snapshot.lock().await.clone().err().unwrap_or_else(|| {
            BackendError::Unavailable("output discovery did not complete".into())
        });
        Err(error)
    }
}

fn run_wayland_worker(
    snapshot: Arc<Mutex<Result<ObservedSnapshot, BackendError>>>,
    events: broadcast::Sender<BackendEvent>,
    mut commands: mpsc::Receiver<WaylandCommand>,
) {
    // cosmic-randr is the official protocol implementation. Its event queue is
    // intentionally isolated here because Wayland proxies are connection-local.
    let (sender, receiver) = cosmic_randr::channel();
    let Ok((mut context, mut queue)) = cosmic_randr::connect(sender) else {
        snapshot
            .blocking_lock()
            .clone_from(&Err(BackendError::Disconnected));
        let _ = events.send(BackendEvent::Disconnected);
        return;
    };
    if context.output_manager.is_none() {
        snapshot
            .blocking_lock()
            .clone_from(&Err(BackendError::Unsupported));
        return;
    }
    let mut generation = SnapshotGeneration(0);
    loop {
        if let Err(error) = context.callback(&mut queue) {
            tracing::warn!(%error, "Wayland output callback failed");
            let _ = events.send(BackendEvent::Disconnected);
            return;
        }
        while let Some(message) = receiver.try_recv() {
            match message {
                cosmic_randr::Message::ManagerDone => {
                    generation.0 = generation.0.saturating_add(1);
                    match map_context(&context, generation) {
                        Ok(new_snapshot) => {
                            snapshot
                                .blocking_lock()
                                .clone_from(&Ok(new_snapshot.clone()));
                            let _ = events.send(BackendEvent::Snapshot(new_snapshot));
                        }
                        Err(error) => {
                            snapshot.blocking_lock().clone_from(&Err(error));
                        }
                    }
                }
                cosmic_randr::Message::ManagerFinished => {
                    let _ = events.send(BackendEvent::Disconnected);
                    return;
                }
                cosmic_randr::Message::Unsupported => {
                    snapshot
                        .blocking_lock()
                        .clone_from(&Err(BackendError::Unsupported));
                }
                _ => {}
            }
        }
        if snapshot.blocking_lock().is_ok() {
            let mut snapshot_history = VecDeque::new();
            if let Ok(initial_snapshot) = snapshot.blocking_lock().clone() {
                remember_snapshot(&mut snapshot_history, initial_snapshot);
            }
            // Once initialized, use the async-aware dispatcher on a small
            // current-thread runtime so commands and Wayland events stay owned
            // by this worker.
            let runtime = build_wayland_runtime();
            let Ok(runtime) = runtime else {
                let _ = events.send(BackendEvent::Disconnected);
                return;
            };
            runtime.block_on(async {
                let mut pending = None;
                loop {
                    let pending_deadline = pending
                        .as_ref()
                        .map(|operation: &PendingWaylandOperation| operation.deadline);
                    tokio::select! {
                        result = context.dispatch(&mut queue) => {
                            if result.is_err() {
                                reject_pending(
                                    &mut pending,
                                    &events,
                                    BackendError::Disconnected,
                                );
                                let _ = events.send(BackendEvent::Disconnected);
                                break;
                            }
                            while let Some(message) = receiver.try_recv() {
                                match message {
                                    cosmic_randr::Message::ManagerDone => {
                                        generation.0 = generation.0.saturating_add(1);
                                        if let Ok(new_snapshot) = map_context(&context, generation) {
                                            update_shared_snapshot(
                                                &snapshot,
                                                Ok(new_snapshot.clone()),
                                            )
                                            .await;
                                            remember_snapshot(
                                                &mut snapshot_history,
                                                new_snapshot.clone(),
                                            );
                                            let _ = events.send(BackendEvent::Snapshot(
                                                new_snapshot.clone(),
                                            ));
                                            if let Some(operation) = pending.as_mut() {
                                                operation.observe_snapshot(new_snapshot);
                                            }
                                            if let Err(error) = advance_unmirror_operation(
                                                &mut context,
                                                pending.as_mut(),
                                            ) {
                                                reject_pending(
                                                    &mut pending,
                                                    &events,
                                                    error,
                                                );
                                            }
                                        }
                                        complete_pending_if_ready(
                                            &mut pending,
                                            &events,
                                        );
                                    }
                                    cosmic_randr::Message::ConfigurationSucceeded => {
                                        if let Some(operation) = pending.as_mut() {
                                            if matches!(
                                                operation.operation,
                                                WaylandOperation::Apply
                                                    | WaylandOperation::Restore
                                            ) {
                                                match set_xwayland_primary_if_changed(
                                                    &mut context,
                                                    operation.xwayland_primary,
                                                ) {
                                                    Ok(true) => {
                                                        if let Err(error) = context.flush() {
                                                            tracing::warn!(
                                                                %error,
                                                                "failed to flush XWayland primary update"
                                                            );
                                                        }
                                                    }
                                                    Ok(false) => {}
                                                    Err(error) => tracing::warn!(
                                                        %error,
                                                        "failed to update XWayland primary output"
                                                    ),
                                                }
                                            }
                                            operation.protocol_succeeded = true;
                                        }
                                        if let Err(error) = advance_unmirror_operation(
                                            &mut context,
                                            pending.as_mut(),
                                        ) {
                                            reject_pending(
                                                &mut pending,
                                                &events,
                                                error,
                                            );
                                        }
                                        complete_pending_if_ready(
                                            &mut pending,
                                            &events,
                                        );
                                    }
                                    cosmic_randr::Message::ConfigurationFailed => {
                                        reject_pending(
                                            &mut pending,
                                            &events,
                                            BackendError::Rejected(
                                                "configuration failed".into(),
                                            ),
                                        );
                                    }
                                    cosmic_randr::Message::ConfigurationCancelled => {
                                        reject_pending(
                                            &mut pending,
                                            &events,
                                            BackendError::Rejected(
                                                "configuration was cancelled".into(),
                                            ),
                                        );
                                    }
                                    cosmic_randr::Message::ManagerFinished => {
                                        reject_pending(
                                            &mut pending,
                                            &events,
                                            BackendError::Disconnected,
                                        );
                                        let _ = events.send(BackendEvent::Disconnected);
                                        return;
                                    }
                                    cosmic_randr::Message::Unsupported => {
                                        update_shared_snapshot(
                                            &snapshot,
                                            Err(BackendError::Unsupported),
                                        )
                                        .await;
                                        reject_pending(
                                            &mut pending,
                                            &events,
                                            BackendError::Unsupported,
                                        );
                                    }
                                }
                            }
                        }
                        command = commands.recv(), if pending.is_none() => {
                            let Some(command) = command else {
                                break;
                            };
                            pending = submit_wayland_command(
                                &mut context,
                                generation,
                                &snapshot_history,
                                command,
                            );
                            complete_pending_if_ready(&mut pending, &events);
                            let _ = context.flush();
                        }
                        () = wait_for_pending_deadline(pending_deadline),
                            if pending_deadline.is_some() =>
                        {
                            if let Some(operation) = pending.as_ref() {
                                tracing::warn!(
                                    transaction = ?operation.transaction,
                                    operation = ?operation.operation,
                                    phase = operation.phase_name(),
                                    "display protocol transaction timed out"
                                );
                            }
                            reject_pending(
                                &mut pending,
                                &events,
                                BackendError::Timeout,
                            );
                        }
                    }
                }
            });
            return;
        }
        if queue.roundtrip(&mut context).is_err() {
            snapshot
                .blocking_lock()
                .clone_from(&Err(BackendError::Disconnected));
            return;
        }
    }
}

fn build_wayland_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
}

async fn wait_for_pending_deadline(deadline: Option<tokio::time::Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn update_shared_snapshot(
    snapshot: &Mutex<Result<ObservedSnapshot, BackendError>>,
    value: Result<ObservedSnapshot, BackendError>,
) {
    snapshot.lock().await.clone_from(&value);
}

fn map_context(
    context: &cosmic_randr::Context,
    generation: SnapshotGeneration,
) -> Result<ObservedSnapshot, BackendError> {
    use crate::domain::{
        Capability, DisplayMode, GlobalCapabilities, HardwareIdentity, ModeId, ObservedOutput,
        OutputCapabilities, OutputId, OutputKind, PixelSize, Point, Scale, Transform,
    };
    use std::collections::{BTreeMap, HashMap};
    use wayland_client::Proxy;

    let mut heads: Vec<_> = context.output_heads.values().collect();
    heads.sort_by(|left, right| left.name.cmp(&right.name));
    let ids: HashMap<_, _> = heads
        .iter()
        .enumerate()
        .map(|(index, head)| (head.wlr_head.id(), OutputId(index as u64 + 1)))
        .collect();
    let names: BTreeMap<_, _> = heads
        .iter()
        .filter_map(|head| {
            ids.get(&head.wlr_head.id())
                .map(|id| (head.name.clone(), *id))
        })
        .collect();
    let mut outputs = BTreeMap::new();
    for head in heads {
        let id = ids[&head.wlr_head.id()];
        let mut ordered_modes: Vec<_> = head.modes.values().collect();
        ordered_modes.sort_by_key(|mode| {
            (
                mode.width,
                mode.height,
                mode.refresh,
                std::cmp::Reverse(mode.preferred),
            )
        });
        let modes: Vec<_> = ordered_modes
            .iter()
            .enumerate()
            .map(|(index, mode)| DisplayMode {
                id: ModeId(index as u64 + 1),
                size: PixelSize {
                    width: mode.width.max(0) as u32,
                    height: mode.height.max(0) as u32,
                },
                refresh_millihz: mode.refresh.max(0) as u32,
                preferred: mode.preferred,
            })
            .collect();
        let current_mode = head.current_mode.as_ref().and_then(|current| {
            ordered_modes
                .iter()
                .position(|mode| &mode.wlr_mode.id() == current)
                .map(|index| ModeId(index as u64 + 1))
        });
        let connector = head.name.clone();
        let internal = connector.starts_with("eDP")
            || connector.starts_with("LVDS")
            || connector.starts_with("DSI");
        let external = connector.starts_with("HDMI")
            || connector.starts_with("DP-")
            || connector.starts_with("DVI");
        let kind = if internal {
            OutputKind::Internal
        } else if external {
            OutputKind::External
        } else {
            OutputKind::Unknown
        };
        let transform = match head.transform {
            Some(wayland_client::protocol::wl_output::Transform::_90) => Transform::Rotate90,
            Some(wayland_client::protocol::wl_output::Transform::_180) => Transform::Rotate180,
            Some(wayland_client::protocol::wl_output::Transform::_270) => Transform::Rotate270,
            Some(wayland_client::protocol::wl_output::Transform::Flipped) => Transform::Flipped,
            Some(wayland_client::protocol::wl_output::Transform::Flipped90) => Transform::Flipped90,
            Some(wayland_client::protocol::wl_output::Transform::Flipped180) => {
                Transform::Flipped180
            }
            Some(wayland_client::protocol::wl_output::Transform::Flipped270) => {
                Transform::Flipped270
            }
            _ => Transform::Normal,
        };
        let scale = Scale::new((head.scale * 1_000.0).round().clamp(500.0, 4_000.0) as u16)
            .unwrap_or_default();
        outputs.insert(
            id,
            ObservedOutput {
                id,
                identity: HardwareIdentity {
                    connector: connector.clone(),
                    make: (!head.make.is_empty()).then(|| head.make.clone()),
                    model: (!head.model.is_empty()).then(|| head.model.clone()),
                    serial: (!head.serial_number.is_empty()).then(|| head.serial_number.clone()),
                },
                display_name: if head.description.is_empty() {
                    connector
                } else {
                    head.description.clone()
                },
                kind,
                kind_is_inferred: true,
                modes,
                enabled: head.enabled,
                current_mode,
                position: Point {
                    x: head.position_x,
                    y: head.position_y,
                },
                scale,
                transform,
                mirroring: head
                    .mirroring
                    .as_ref()
                    .and_then(|name| names.get(name).copied()),
                is_xwayland_primary: head.xwayland_primary.unwrap_or(false),
                capabilities: OutputCapabilities {
                    configuration: Capability::Supported(()),
                    fractional_scale: Capability::Degraded(
                        (),
                        "accepted scales are verified by compositor test",
                    ),
                    explicit_mirroring: if context.cosmic_output_manager.is_some() {
                        Capability::Supported(())
                    } else {
                        Capability::Unsupported("COSMIC output extension is not advertised")
                    },
                },
            },
        );
    }
    let cosmic_version = context
        .cosmic_output_manager
        .as_ref()
        .map_or(0, wayland_client::Proxy::version);
    Ok(ObservedSnapshot {
        generation,
        outputs,
        capabilities: GlobalCapabilities {
            output_management: Capability::Supported(()),
            test_configuration: Capability::Supported(()),
            explicit_mirroring: if cosmic_version > 0 {
                Capability::Supported(())
            } else {
                Capability::Unsupported("COSMIC output extension is not advertised")
            },
            xwayland_primary: if cosmic_version >= 3 {
                Capability::Supported(())
            } else {
                Capability::Unsupported("COSMIC output management v3 is required")
            },
            identification_overlay: Capability::Unknown,
        },
    })
}

fn submit_wayland_command(
    context: &mut cosmic_randr::Context,
    current_generation: SnapshotGeneration,
    snapshot_history: &VecDeque<ObservedSnapshot>,
    command: WaylandCommand,
) -> Option<PendingWaylandOperation> {
    let (transaction, generation, configuration, operation, reply) = match command {
        WaylandCommand::Test {
            transaction,
            generation,
            configuration,
            reply,
        } => (
            transaction,
            generation,
            configuration,
            WaylandOperation::Test,
            PendingWaylandReply::Test(reply),
        ),
        WaylandCommand::Apply {
            transaction,
            generation,
            configuration,
            reply,
        } => (
            transaction,
            generation,
            configuration,
            WaylandOperation::Apply,
            PendingWaylandReply::Apply(reply),
        ),
        WaylandCommand::Restore {
            transaction,
            generation,
            configuration,
            reply,
        } => (
            transaction,
            generation,
            configuration,
            WaylandOperation::Restore,
            PendingWaylandReply::Apply(reply),
        ),
    };
    let (effective_generation, provisional_observed_snapshot) =
        match effective_generation(generation, current_generation, snapshot_history) {
            Ok(effective_generation) => (effective_generation, None),
            Err(GenerationMismatch::StateChanged)
                if matches!(operation, WaylandOperation::Apply) =>
            {
                match tested_candidate_snapshot(
                    generation,
                    current_generation,
                    snapshot_history,
                    &configuration,
                ) {
                    Ok(snapshot) => {
                        tracing::debug!(
                            requested_generation = generation.0,
                            provisional_generation = current_generation.0,
                            "accepted tested candidate while preserving its pre-test baseline"
                        );
                        (generation, Some(snapshot))
                    }
                    Err(reason) => {
                        tracing::warn!(
                            requested_generation = generation.0,
                            current_generation = current_generation.0,
                            ?reason,
                            "rejected stale display transaction"
                        );
                        reply.send_error(BackendError::StaleGeneration);
                        return None;
                    }
                }
            }
            Err(reason) => {
                tracing::warn!(
                    requested_generation = generation.0,
                    current_generation = current_generation.0,
                    ?reason,
                    "rejected stale display transaction"
                );
                reply.send_error(BackendError::StaleGeneration);
                return None;
            }
        };
    if generation != effective_generation {
        tracing::debug!(
            requested_generation = generation.0,
            effective_generation = effective_generation.0,
            "accepted semantically equivalent display generation"
        );
    }
    let Some(baseline_snapshot) = snapshot_history
        .iter()
        .rev()
        .find(|snapshot| snapshot.generation == effective_generation)
        .cloned()
    else {
        reply.send_error(BackendError::StaleGeneration);
        return None;
    };
    let xwayland_primary = configuration.xwayland_primary;
    let leaving_mirror = outputs_leaving_mirror(&baseline_snapshot, &configuration);
    if matches!(operation, WaylandOperation::Test) && !leaving_mirror.is_empty() {
        tracing::debug!(
            ?transaction,
            outputs = ?leaving_mirror,
            "skipping compositor test for explicit unmirror transition"
        );
        return Some(PendingWaylandOperation {
            transaction,
            generation: effective_generation,
            operation,
            xwayland_primary,
            expected_configuration: configuration,
            baseline_snapshot,
            reply,
            phase: PendingWaylandPhase::Standard,
            protocol_succeeded: true,
            observed_snapshot: None,
            deadline: tokio::time::Instant::now() + WAYLAND_TRANSACTION_TIMEOUT,
        });
    }
    let protocol = if leaving_mirror.is_empty() {
        build_protocol_configuration(context, &baseline_snapshot, &configuration)
    } else {
        build_unmirror_configuration(context, &leaving_mirror)
    };
    match protocol {
        Ok(protocol) => {
            match operation {
                WaylandOperation::Test => {
                    protocol.test();
                }
                WaylandOperation::Apply | WaylandOperation::Restore => {
                    protocol.apply();
                }
            }
            tracing::debug!(?transaction, ?operation, "submitted display transaction");
            Some(PendingWaylandOperation {
                transaction,
                generation: effective_generation,
                operation,
                xwayland_primary,
                expected_configuration: configuration,
                baseline_snapshot,
                reply,
                phase: if leaving_mirror.is_empty() {
                    PendingWaylandPhase::Standard
                } else {
                    tracing::debug!(
                        ?transaction,
                        outputs = ?leaving_mirror,
                        "submitted minimal explicit unmirror transition"
                    );
                    PendingWaylandPhase::Unmirroring {
                        outputs: leaving_mirror,
                        transition_snapshot: None,
                    }
                },
                protocol_succeeded: false,
                observed_snapshot: provisional_observed_snapshot,
                deadline: tokio::time::Instant::now() + WAYLAND_TRANSACTION_TIMEOUT,
            })
        }
        Err(error) => {
            tracing::warn!(
                ?transaction,
                reason = "invalid_configuration",
                "rejected display transaction before protocol submission"
            );
            reply.send_error(error);
            None
        }
    }
}

pub(crate) fn outputs_leaving_mirror(
    baseline_snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
) -> std::collections::BTreeSet<crate::domain::OutputId> {
    baseline_snapshot
        .outputs
        .iter()
        .filter_map(|(&id, previous)| {
            let configured = configuration.outputs.get(&id)?;
            (previous.enabled
                && previous.mirroring.is_some()
                && configured.enabled
                && configured.mirror_of.is_none())
            .then_some(id)
        })
        .collect()
}

fn build_unmirror_configuration(
    context: &mut cosmic_randr::Context,
    outputs: &std::collections::BTreeSet<crate::domain::OutputId>,
) -> Result<cosmic_randr::context::Configuration, BackendError> {
    let mut heads: Vec<_> = context.output_heads.values().collect();
    heads.sort_by(|left, right| left.name.cmp(&right.name));
    let names: std::collections::BTreeMap<_, _> = heads
        .iter()
        .enumerate()
        .map(|(index, head)| (crate::domain::OutputId(index as u64 + 1), head.name.clone()))
        .collect();
    let mut protocol = context.create_output_config();
    for id in outputs {
        let name = names.get(id).ok_or(BackendError::StaleGeneration)?;
        tracing::debug!(output = %name, "enabling former mirror target without physical properties");
        protocol
            .enable_head(name, None)
            .map_err(|error| BackendError::InvalidData(error.to_string()))?;
    }
    Ok(protocol)
}

fn advance_unmirror_operation(
    context: &mut cosmic_randr::Context,
    pending: Option<&mut PendingWaylandOperation>,
) -> Result<(), BackendError> {
    let Some(pending) = pending else {
        return Ok(());
    };
    let PendingWaylandPhase::Unmirroring {
        transition_snapshot,
        ..
    } = &mut pending.phase
    else {
        return Ok(());
    };
    if !pending.protocol_succeeded {
        return Ok(());
    }
    let Some(snapshot) = transition_snapshot.take() else {
        return Ok(());
    };
    if configuration_matches_snapshot(&pending.expected_configuration, &snapshot) {
        tracing::debug!(
            ?pending.transaction,
            generation = snapshot.generation.0,
            "minimal unmirror transition already matches the requested layout"
        );
        pending.phase = PendingWaylandPhase::Standard;
        pending.observed_snapshot = Some(snapshot);
        return Ok(());
    }

    let protocol =
        build_protocol_configuration(context, &snapshot, &pending.expected_configuration)?;
    protocol.apply();
    context
        .flush()
        .map_err(|error| BackendError::InvalidData(error.to_string()))?;
    tracing::debug!(
        ?pending.transaction,
        generation = snapshot.generation.0,
        "submitted final independent display settings after unmirror"
    );
    pending.phase = PendingWaylandPhase::Standard;
    pending.protocol_succeeded = false;
    pending.observed_snapshot = None;
    pending.deadline = tokio::time::Instant::now() + WAYLAND_TRANSACTION_TIMEOUT;
    Ok(())
}

fn complete_pending_if_ready(
    pending: &mut Option<PendingWaylandOperation>,
    events: &broadcast::Sender<BackendEvent>,
) {
    let Some(operation) = pending.as_ref() else {
        return;
    };
    if !operation.is_ready() {
        return;
    }
    let Some(pending) = pending.take() else {
        return;
    };
    match (pending.operation, pending.reply) {
        (WaylandOperation::Test, PendingWaylandReply::Test(reply)) => {
            let _ = events.send(BackendEvent::TestSucceeded {
                transaction: pending.transaction,
                generation: pending.generation,
            });
            let _ = reply.send(Ok(TestResult {
                baseline: pending.baseline_snapshot,
                accepted_generation: pending.generation,
            }));
        }
        (
            WaylandOperation::Apply | WaylandOperation::Restore,
            PendingWaylandReply::Apply(reply),
        ) => {
            let Some(snapshot) = pending.observed_snapshot else {
                let _ = reply.send(Err(BackendError::InvalidData(
                    "confirmed display transaction is missing its resulting snapshot".into(),
                )));
                return;
            };
            let _ = events.send(BackendEvent::ApplyAccepted {
                transaction: pending.transaction,
                generation: snapshot.generation,
            });
            let _ = reply.send(Ok(snapshot));
        }
        (_, reply) => {
            reply.send_error(BackendError::InvalidData(
                "display transaction reply type did not match its operation".into(),
            ));
        }
    }
}

fn reject_pending(
    pending: &mut Option<PendingWaylandOperation>,
    events: &broadcast::Sender<BackendEvent>,
    error: BackendError,
) {
    let Some(pending) = pending.take() else {
        tracing::warn!(%error, "received configuration failure without a pending transaction");
        return;
    };
    let _ = events.send(BackendEvent::Rejected {
        transaction: pending.transaction,
        error: error.clone(),
    });
    pending.reply.send_error(error);
}

fn build_protocol_configuration(
    context: &mut cosmic_randr::Context,
    baseline_snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
) -> Result<cosmic_randr::context::Configuration, BackendError> {
    use cosmic_randr::context::HeadConfiguration;
    use wayland_client::protocol::wl_output;

    let mut heads: Vec<_> = context.output_heads.values().cloned().collect();
    heads.sort_by(|left, right| left.name.cmp(&right.name));
    let names: std::collections::BTreeMap<_, _> = heads
        .iter()
        .enumerate()
        .map(|(index, head)| (crate::domain::OutputId(index as u64 + 1), head.name.clone()))
        .collect();
    let mode_data: std::collections::BTreeMap<_, _> = heads
        .iter()
        .enumerate()
        .map(|(index, head)| {
            let id = crate::domain::OutputId(index as u64 + 1);
            let mut modes: Vec<_> = head.modes.values().cloned().collect();
            modes.sort_by_key(|mode| {
                (
                    mode.width,
                    mode.height,
                    mode.refresh,
                    std::cmp::Reverse(mode.preferred),
                )
            });
            (id, modes)
        })
        .collect();
    let baseline = DisplayConfiguration::from_snapshot(baseline_snapshot);
    let mut protocol = context.create_output_config();
    for (&id, configured) in &configuration.outputs {
        let previous = baseline
            .outputs
            .get(&id)
            .ok_or(BackendError::StaleGeneration)?;
        let action = protocol_head_action(previous, configured);
        if action == ProtocolHeadAction::Unchanged {
            continue;
        }
        let configured = &configuration.outputs[&id];
        let name = names.get(&id).ok_or(BackendError::StaleGeneration)?;
        if action == ProtocolHeadAction::Disable {
            tracing::debug!(output = %name, "disabling changed output");
            protocol
                .disable_head(name)
                .map_err(|error| BackendError::InvalidData(error.to_string()))?;
            continue;
        }
        let ProtocolHeadAction::Configure { mirror_of, delta } = action else {
            continue;
        };
        let mode = if delta.mode {
            Some(
                configured
                    .mode
                    .and_then(|mode_id| {
                        mode_data
                            .get(&id)?
                            .get(mode_id.0.saturating_sub(1) as usize)
                    })
                    .ok_or_else(|| BackendError::InvalidData(format!("missing mode for {name}")))?,
            )
        } else {
            None
        };
        let transform = match configured.transform {
            crate::domain::Transform::Normal => wl_output::Transform::Normal,
            crate::domain::Transform::Rotate90 => wl_output::Transform::_90,
            crate::domain::Transform::Rotate180 => wl_output::Transform::_180,
            crate::domain::Transform::Rotate270 => wl_output::Transform::_270,
            crate::domain::Transform::Flipped => wl_output::Transform::Flipped,
            crate::domain::Transform::Flipped90 => wl_output::Transform::Flipped90,
            crate::domain::Transform::Flipped180 => wl_output::Transform::Flipped180,
            crate::domain::Transform::Flipped270 => wl_output::Transform::Flipped270,
        };
        let args = HeadConfiguration {
            size: mode.map(|mode| (mode.width.max(0) as u32, mode.height.max(0) as u32)),
            refresh: mode.map(|mode| mode.refresh as f32 / 1_000.0),
            adaptive_sync: None,
            pos: delta
                .position
                .then_some((configured.position.x, configured.position.y)),
            scale: delta.scale.then_some(configured.scale.as_f64()),
            transform: delta.transform.then_some(transform),
        };
        let args = delta.has_properties().then_some(args);
        if let Some(source) = mirror_of {
            let source_name = names.get(&source).ok_or(BackendError::StaleGeneration)?;
            let entering_mirror = previous.mirror_of != Some(source);
            tracing::debug!(
                output = %name,
                mirror_source = %source_name,
                entering_mirror,
                mode_changed = delta.mode,
                scale_changed = delta.scale,
                transform_changed = delta.transform,
                "configuring explicit output mirror delta"
            );
            protocol
                .mirror_head(name, source_name, args)
                .map_err(|error| BackendError::InvalidData(error.to_string()))?;
        } else {
            let leaving_mirror = previous.mirror_of.is_some();
            tracing::debug!(
                output = %name,
                leaving_mirror,
                mode_changed = delta.mode,
                position_changed = delta.position,
                scale_changed = delta.scale,
                transform_changed = delta.transform,
                "configuring output delta"
            );
            protocol
                .enable_head(name, args)
                .map_err(|error| BackendError::InvalidData(error.to_string()))?;
        }
    }
    Ok(protocol)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
// These flags deliberately mirror the four independently optional fields in
// cosmic-randr's HeadConfiguration.
#[allow(clippy::struct_excessive_bools)]
struct HeadDelta {
    mode: bool,
    position: bool,
    scale: bool,
    transform: bool,
}

impl HeadDelta {
    fn has_properties(self) -> bool {
        self.mode || self.position || self.scale || self.transform
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtocolHeadAction {
    Unchanged,
    Disable,
    Configure {
        mirror_of: Option<crate::domain::OutputId>,
        delta: HeadDelta,
    },
}

fn protocol_head_action(
    previous: &crate::domain::OutputConfiguration,
    configured: &crate::domain::OutputConfiguration,
) -> ProtocolHeadAction {
    if !configured.enabled {
        return if previous.enabled {
            ProtocolHeadAction::Disable
        } else {
            ProtocolHeadAction::Unchanged
        };
    }

    let newly_enabled = !previous.enabled;
    let mirror_changed = previous.mirror_of != configured.mirror_of;
    let leaving_mirror = previous.mirror_of.is_some() && configured.mirror_of.is_none();
    if configured.mirror_of.is_some() {
        return if mirror_changed || newly_enabled {
            // COSMIC Settings changes mirror membership without resending
            // physical properties. In particular, a mirror target may not
            // report a current mode, so deriving a mode delta here would make
            // rollback impossible to construct.
            ProtocolHeadAction::Configure {
                mirror_of: configured.mirror_of,
                delta: HeadDelta::default(),
            }
        } else {
            ProtocolHeadAction::Unchanged
        };
    }
    let delta = HeadDelta {
        // The worker normally intercepts this transition and first enables the
        // head without properties. Keeping a complete fallback delta here
        // makes a later independent phase deterministic if it is ever built
        // directly from an older mirror snapshot.
        mode: newly_enabled || leaving_mirror || previous.mode != configured.mode,
        position: configured.mirror_of.is_none()
            && (newly_enabled || leaving_mirror || previous.position != configured.position),
        scale: newly_enabled || leaving_mirror || previous.scale != configured.scale,
        transform: newly_enabled || leaving_mirror || previous.transform != configured.transform,
    };
    if !mirror_changed && !delta.has_properties() {
        ProtocolHeadAction::Unchanged
    } else {
        ProtocolHeadAction::Configure {
            mirror_of: configured.mirror_of,
            delta,
        }
    }
}

fn current_xwayland_primary(context: &cosmic_randr::Context) -> Option<crate::domain::OutputId> {
    let mut heads: Vec<_> = context.output_heads.values().collect();
    heads.sort_by(|left, right| left.name.cmp(&right.name));
    heads
        .iter()
        .position(|head| head.xwayland_primary == Some(true))
        .map(|index| crate::domain::OutputId(index as u64 + 1))
}

fn set_xwayland_primary_if_changed(
    context: &mut cosmic_randr::Context,
    primary: Option<crate::domain::OutputId>,
) -> Result<bool, BackendError> {
    if !xwayland_primary_change_required(current_xwayland_primary(context), primary) {
        return Ok(false);
    }
    let name = if let Some(primary) = primary {
        let index = usize::try_from(primary.0.saturating_sub(1))
            .map_err(|_| BackendError::StaleGeneration)?;
        let mut heads: Vec<_> = context.output_heads.values().collect();
        heads.sort_by(|left, right| left.name.cmp(&right.name));
        Some(
            heads
                .get(index)
                .ok_or(BackendError::StaleGeneration)?
                .name
                .clone(),
        )
    } else {
        None
    };
    context
        .set_xwayland_primary(name.as_deref())
        .map_err(|error| BackendError::InvalidData(error.to_string()))?;
    Ok(true)
}

fn xwayland_primary_change_required(
    current: Option<crate::domain::OutputId>,
    requested: Option<crate::domain::OutputId>,
) -> bool {
    current != requested
}

#[async_trait]
impl OutputBackend for WaylandBackend {
    async fn snapshot(&self) -> Result<ObservedSnapshot, BackendError> {
        self.snapshot.lock().await.clone()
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
        let (reply, response) = oneshot::channel();
        self.commands
            .send(WaylandCommand::Test {
                transaction,
                generation,
                configuration,
                reply,
            })
            .await
            .map_err(|_| BackendError::Disconnected)?;
        response.await.map_err(|_| BackendError::Disconnected)?
    }

    async fn apply(
        &self,
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
    ) -> Result<ObservedSnapshot, BackendError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(WaylandCommand::Apply {
                transaction,
                generation,
                configuration,
                reply,
            })
            .await
            .map_err(|_| BackendError::Disconnected)?;
        response.await.map_err(|_| BackendError::Disconnected)?
    }

    async fn restore(
        &self,
        transaction: TransactionId,
        generation: SnapshotGeneration,
        configuration: DisplayConfiguration,
    ) -> Result<ObservedSnapshot, BackendError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(WaylandCommand::Restore {
                transaction,
                generation,
                configuration,
                reply,
            })
            .await
            .map_err(|_| BackendError::Disconnected)?;
        response.await.map_err(|_| BackendError::Disconnected)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Capability, ModeId, OutputId, Point, Scale, Transform};
    use crate::test_support::snapshot;

    fn pending(operation: WaylandOperation) -> PendingWaylandOperation {
        let observed = snapshot(1);
        let expected_configuration = DisplayConfiguration::from_snapshot(&observed);
        let reply = match operation {
            WaylandOperation::Test => {
                let (reply, _response) = oneshot::channel();
                PendingWaylandReply::Test(reply)
            }
            WaylandOperation::Apply | WaylandOperation::Restore => {
                let (reply, _response) = oneshot::channel();
                PendingWaylandReply::Apply(reply)
            }
        };
        PendingWaylandOperation {
            transaction: TransactionId(1),
            generation: SnapshotGeneration(1),
            operation,
            xwayland_primary: None,
            expected_configuration,
            baseline_snapshot: observed,
            reply,
            phase: PendingWaylandPhase::Standard,
            protocol_succeeded: false,
            observed_snapshot: None,
            deadline: tokio::time::Instant::now() + WAYLAND_TRANSACTION_TIMEOUT,
        }
    }

    #[test]
    fn test_operation_requires_the_protocol_response() {
        let mut pending = pending(WaylandOperation::Test);
        assert!(!pending.is_ready());
        pending.protocol_succeeded = true;
        assert!(pending.is_ready());
    }

    #[test]
    fn apply_requires_protocol_success_and_resulting_snapshot() {
        let mut pending = pending(WaylandOperation::Apply);
        pending.protocol_succeeded = true;
        assert!(!pending.is_ready());
        pending.observed_snapshot = Some(snapshot(1));
        assert!(pending.is_ready());
    }

    #[test]
    fn apply_with_a_provisional_candidate_completes_on_protocol_success() {
        let mut pending = pending(WaylandOperation::Apply);
        pending.observed_snapshot = Some(snapshot(1));

        assert!(!pending.is_ready());
        pending.protocol_succeeded = true;
        assert!(pending.is_ready());
    }

    #[test]
    fn unmirror_phase_waits_for_an_independent_snapshot_and_protocol_success() {
        let mut pending = pending(WaylandOperation::Apply);
        pending.phase = PendingWaylandPhase::Unmirroring {
            outputs: std::collections::BTreeSet::from([OutputId(1)]),
            transition_snapshot: None,
        };
        let mut still_mirrored = snapshot(1);
        still_mirrored
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .mirroring = Some(OutputId(2));
        pending.observe_snapshot(still_mirrored);
        pending.protocol_succeeded = true;

        assert!(!pending.is_ready());
        assert!(matches!(
            pending.phase,
            PendingWaylandPhase::Unmirroring {
                transition_snapshot: None,
                ..
            }
        ));

        pending.observe_snapshot(snapshot(1));
        assert!(matches!(
            pending.phase,
            PendingWaylandPhase::Unmirroring {
                transition_snapshot: Some(_),
                ..
            }
        ));
        assert!(!pending.is_ready());
    }

    #[test]
    fn apply_ignores_a_snapshot_that_does_not_match_the_requested_configuration() {
        let observed = snapshot(1);
        let mut pending = pending(WaylandOperation::Apply);
        pending
            .expected_configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .enabled = false;

        pending.protocol_succeeded = true;
        pending.observe_snapshot(observed);

        assert!(!pending.is_ready());
        assert!(pending.observed_snapshot.is_none());
    }

    #[test]
    fn apply_accepts_only_the_snapshot_matching_the_requested_configuration() {
        let observed = snapshot(1);
        let mut pending = pending(WaylandOperation::Apply);
        pending.expected_configuration = DisplayConfiguration::from_snapshot(&observed);

        pending.protocol_succeeded = true;
        pending.observe_snapshot(observed.clone());

        assert!(pending.is_ready());
        assert_eq!(pending.observed_snapshot, Some(observed));
    }

    #[test]
    fn apply_accepts_a_snapshot_with_an_equivalent_global_translation() {
        let mut observed = snapshot(1);
        let mut pending = pending(WaylandOperation::Apply);
        pending.expected_configuration = DisplayConfiguration::from_snapshot(&observed);
        observed.outputs.get_mut(&OutputId(1)).unwrap().position = Point { x: 500, y: 700 };

        pending.protocol_succeeded = true;
        pending.observe_snapshot(observed.clone());

        assert!(pending.is_ready());
        assert_eq!(pending.observed_snapshot, Some(observed));
    }

    #[test]
    fn xwayland_primary_is_updated_only_when_the_requested_output_changes() {
        assert!(!xwayland_primary_change_required(None, None));
        assert!(!xwayland_primary_change_required(
            Some(OutputId(1)),
            Some(OutputId(1)),
        ));
        assert!(xwayland_primary_change_required(None, Some(OutputId(1))));
        assert!(xwayland_primary_change_required(
            Some(OutputId(1)),
            Some(OutputId(2)),
        ));
    }

    #[test]
    fn pure_mirror_change_has_no_physical_properties() {
        let observed = snapshot(2);
        let baseline = DisplayConfiguration::from_snapshot(&observed);
        let mut candidate = baseline.clone();
        candidate.outputs.get_mut(&OutputId(2)).unwrap().mirror_of = Some(OutputId(1));

        assert_eq!(
            protocol_head_action(
                &baseline.outputs[&OutputId(2)],
                &candidate.outputs[&OutputId(2)]
            ),
            ProtocolHeadAction::Configure {
                mirror_of: Some(OutputId(1)),
                delta: HeadDelta::default(),
            }
        );
        assert_eq!(
            protocol_head_action(
                &baseline.outputs[&OutputId(1)],
                &candidate.outputs[&OutputId(1)]
            ),
            ProtocolHeadAction::Unchanged
        );
    }

    #[test]
    fn adding_a_mirror_target_leaves_an_opaque_existing_target_unchanged() {
        let mut observed = snapshot(3);
        let existing_target = observed.outputs.get_mut(&OutputId(2)).unwrap();
        existing_target.current_mode = None;
        existing_target.mirroring = Some(OutputId(1));
        let baseline = DisplayConfiguration::from_snapshot(&observed);
        let mut candidate = baseline.clone();
        candidate.outputs.get_mut(&OutputId(3)).unwrap().mirror_of = Some(OutputId(1));

        assert_eq!(
            protocol_head_action(
                &baseline.outputs[&OutputId(2)],
                &candidate.outputs[&OutputId(2)]
            ),
            ProtocolHeadAction::Unchanged
        );
        assert_eq!(
            protocol_head_action(
                &baseline.outputs[&OutputId(3)],
                &candidate.outputs[&OutputId(3)]
            ),
            ProtocolHeadAction::Configure {
                mirror_of: Some(OutputId(1)),
                delta: HeadDelta::default(),
            }
        );
    }

    #[test]
    fn entering_mirror_ignores_unreported_mode_and_other_physical_differences() {
        let observed = snapshot(2);
        let baseline = DisplayConfiguration::from_snapshot(&observed);
        let mut candidate = baseline.clone();
        let target = candidate.outputs.get_mut(&OutputId(2)).unwrap();
        target.mode = None;
        target.position = Point { x: 0, y: 500 };
        target.scale = Scale::new(1_250).unwrap();
        target.transform = Transform::Rotate90;
        target.mirror_of = Some(OutputId(1));

        assert_eq!(
            protocol_head_action(
                &baseline.outputs[&OutputId(2)],
                &candidate.outputs[&OutputId(2)]
            ),
            ProtocolHeadAction::Configure {
                mirror_of: Some(OutputId(1)),
                delta: HeadDelta::default(),
            }
        );
    }

    #[test]
    fn leaving_mirror_group_is_detected_for_the_minimal_transition() {
        let observed = snapshot(2);
        let candidate = DisplayConfiguration::from_snapshot(&observed);
        let mut mirrored_snapshot = observed;
        mirrored_snapshot
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mirroring = Some(OutputId(1));

        assert_eq!(
            outputs_leaving_mirror(&mirrored_snapshot, &candidate),
            std::collections::BTreeSet::from([OutputId(2)])
        );
    }

    #[test]
    fn real_mode_change_emits_only_mode_properties() {
        let observed = snapshot(1);
        let baseline = DisplayConfiguration::from_snapshot(&observed);
        let mut candidate = baseline.clone();
        candidate.outputs.get_mut(&OutputId(1)).unwrap().mode = Some(ModeId(2));

        assert_eq!(
            protocol_head_action(
                &baseline.outputs[&OutputId(1)],
                &candidate.outputs[&OutputId(1)]
            ),
            ProtocolHeadAction::Configure {
                mirror_of: None,
                delta: HeadDelta {
                    mode: true,
                    ..HeadDelta::default()
                },
            }
        );
    }

    #[test]
    fn wayland_runtime_drives_transaction_deadlines() {
        let runtime = build_wayland_runtime().unwrap();

        runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1);
            wait_for_pending_deadline(Some(deadline)).await;
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_update_does_not_block_a_current_thread_runtime() {
        let snapshot = Mutex::new(Err(BackendError::Unavailable("initializing".into())));

        update_shared_snapshot(&snapshot, Err(BackendError::Unsupported)).await;

        assert_eq!(*snapshot.lock().await, Err(BackendError::Unsupported));
    }

    fn equivalent_history() -> VecDeque<ObservedSnapshot> {
        let first = snapshot(2);
        let mut second = first.clone();
        second.generation = SnapshotGeneration(2);
        VecDeque::from([first, second])
    }

    #[test]
    fn older_generation_is_accepted_when_observed_state_is_identical() {
        assert_eq!(
            effective_generation(
                SnapshotGeneration(1),
                SnapshotGeneration(2),
                &equivalent_history(),
            ),
            Ok(SnapshotGeneration(2))
        );
    }

    #[test]
    fn real_output_changes_reject_an_older_generation() {
        type SnapshotChange = Box<dyn Fn(&mut ObservedSnapshot)>;
        let changes: Vec<SnapshotChange> = vec![
            Box::new(|snapshot| {
                snapshot.outputs.get_mut(&OutputId(2)).unwrap().current_mode = Some(ModeId(2));
            }),
            Box::new(|snapshot| {
                snapshot.outputs.get_mut(&OutputId(2)).unwrap().position =
                    Point { x: 1_000, y: 20 };
            }),
            Box::new(|snapshot| {
                snapshot.outputs.get_mut(&OutputId(2)).unwrap().scale = Scale::new(1_250).unwrap();
            }),
            Box::new(|snapshot| {
                snapshot.outputs.get_mut(&OutputId(2)).unwrap().transform = Transform::Rotate90;
            }),
            Box::new(|snapshot| {
                snapshot.outputs.remove(&OutputId(2));
            }),
            Box::new(|snapshot| {
                snapshot
                    .outputs
                    .get_mut(&OutputId(2))
                    .unwrap()
                    .capabilities
                    .configuration = Capability::Unsupported("fixture");
            }),
        ];

        for change in changes {
            let mut history = equivalent_history();
            change(history.back_mut().unwrap());
            assert_eq!(
                effective_generation(SnapshotGeneration(1), SnapshotGeneration(2), &history,),
                Err(GenerationMismatch::StateChanged)
            );
        }
    }

    #[test]
    fn global_capability_changes_reject_an_older_generation() {
        let mut history = equivalent_history();
        history.back_mut().unwrap().capabilities.test_configuration =
            Capability::Unsupported("fixture");

        assert_eq!(
            effective_generation(SnapshotGeneration(1), SnapshotGeneration(2), &history,),
            Err(GenerationMismatch::StateChanged)
        );
    }

    #[test]
    fn apply_accepts_a_published_test_candidate_with_the_original_baseline() {
        let mut baseline = snapshot(2);
        baseline.outputs.get_mut(&OutputId(2)).unwrap().mirroring = Some(OutputId(1));
        let mut candidate = DisplayConfiguration::from_snapshot(&baseline);
        candidate.outputs.get_mut(&OutputId(2)).unwrap().mirror_of = None;
        candidate.outputs.get_mut(&OutputId(2)).unwrap().position = Point { x: 1_920, y: 0 };

        let mut provisional = baseline.clone();
        provisional.generation = SnapshotGeneration(2);
        let configured = &candidate.outputs[&OutputId(2)];
        let provisional_target = provisional.outputs.get_mut(&OutputId(2)).unwrap();
        provisional_target.current_mode = configured.mode;
        provisional_target.position = configured.position;
        provisional_target.scale = configured.scale;
        provisional_target.transform = configured.transform;
        provisional_target.mirroring = configured.mirror_of;
        let history = VecDeque::from([baseline.clone(), provisional.clone()]);

        assert_eq!(
            effective_generation(SnapshotGeneration(1), SnapshotGeneration(2), &history),
            Err(GenerationMismatch::StateChanged)
        );
        assert_eq!(
            tested_candidate_snapshot(
                SnapshotGeneration(1),
                SnapshotGeneration(2),
                &history,
                &candidate,
            ),
            Ok(provisional)
        );
        assert_eq!(
            protocol_head_action(
                &DisplayConfiguration::from_snapshot(&baseline).outputs[&OutputId(2)],
                &candidate.outputs[&OutputId(2)],
            ),
            ProtocolHeadAction::Configure {
                mirror_of: None,
                delta: HeadDelta {
                    mode: true,
                    position: true,
                    scale: true,
                    transform: true,
                },
            }
        );
    }

    #[test]
    fn apply_rejects_a_test_candidate_when_protocol_inventory_changed() {
        type SnapshotChange = Box<dyn Fn(&mut ObservedSnapshot)>;
        let changes: Vec<SnapshotChange> = vec![
            Box::new(|snapshot| {
                snapshot
                    .outputs
                    .get_mut(&OutputId(2))
                    .unwrap()
                    .identity
                    .serial = Some("REPLACED".into());
            }),
            Box::new(|snapshot| {
                snapshot.outputs.get_mut(&OutputId(2)).unwrap().modes.pop();
            }),
            Box::new(|snapshot| {
                snapshot
                    .outputs
                    .get_mut(&OutputId(2))
                    .unwrap()
                    .capabilities
                    .configuration = Capability::Unsupported("fixture");
            }),
            Box::new(|snapshot| {
                snapshot.outputs.remove(&OutputId(2));
            }),
            Box::new(|snapshot| {
                snapshot.capabilities.test_configuration = Capability::Unsupported("fixture");
            }),
        ];

        for change in changes {
            let baseline = snapshot(2);
            let candidate = DisplayConfiguration::from_snapshot(&baseline);
            let mut provisional = baseline.clone();
            provisional.generation = SnapshotGeneration(2);
            change(&mut provisional);
            let history = VecDeque::from([baseline, provisional]);

            assert_eq!(
                tested_candidate_snapshot(
                    SnapshotGeneration(1),
                    SnapshotGeneration(2),
                    &history,
                    &candidate,
                ),
                Err(GenerationMismatch::StateChanged)
            );
        }
    }

    #[test]
    fn unknown_or_evicted_generations_are_rejected() {
        let mut history = VecDeque::new();
        for generation in 1..=SNAPSHOT_HISTORY_LIMIT as u64 + 1 {
            let mut observed = snapshot(2);
            observed.generation = SnapshotGeneration(generation);
            remember_snapshot(&mut history, observed);
        }

        assert_eq!(history.len(), SNAPSHOT_HISTORY_LIMIT);
        assert_eq!(
            effective_generation(
                SnapshotGeneration(1),
                SnapshotGeneration(SNAPSHOT_HISTORY_LIMIT as u64 + 1),
                &history,
            ),
            Err(GenerationMismatch::UnknownGeneration)
        );
        assert_eq!(
            effective_generation(
                SnapshotGeneration(99),
                SnapshotGeneration(SNAPSHOT_HISTORY_LIMIT as u64 + 1),
                &history,
            ),
            Err(GenerationMismatch::UnknownGeneration)
        );
    }
}
