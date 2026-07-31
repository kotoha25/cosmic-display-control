// SPDX-License-Identifier: MPL-2.0

//! Full COSMIC settings application.
// Declarative COSMIC view/update functions are intentionally kept together so
// every UI side effect remains visible in the application's single reducer.
#![allow(clippy::too_many_lines, clippy::missing_errors_doc)]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex as StandardMutex};

use cosmic::app::Task;
use cosmic::iced::event::wayland::{Event as WaylandEvent, OutputEvent};
use cosmic::iced::event::{PlatformSpecific, listen_raw};
use cosmic::iced::window;
use cosmic::iced::{Alignment, Length, Radians, Rotation, Subscription};
use cosmic::prelude::*;
use cosmic::widget;
use tokio::sync::Mutex;
use wayland_client::protocol::wl_output::WlOutput;

use crate::backend::{OutputBackend, WaylandBackend};
use crate::domain::{
    ConfigurationDraft, DisplayConfiguration, DisplayMode, MirrorError, MirrorGroup, MirrorPlan,
    MirrorRequest, ModeId, MoveDirection, ObservedSnapshot, OutputId, OutputKind, PixelSize, Point,
    Preset, Scale, TransactionId, Transform, ValidationIssue, active_mirror_groups,
    configuration_matches_snapshot, configured_mirror_groups, display_number, extend_configuration,
    move_selected_positions, plan_mirror, rebase_draft, validate,
};
use crate::identification::{
    IDENTIFICATION_DURATION, WaylandOutputRegistry, hide_surface, show_surface,
};
use crate::integration::{
    NotificationAction, PortalNotificationOverlay, choose_profile_export_destination,
    choose_profile_to_import,
};
use crate::persistence::{FileConfigurationStore, MemoryConfigurationStore};
use crate::profile::{
    AutomationAction, AutomationTrigger, DisplayProfile, MatchConfidence, ProfileAdaptation,
    ProfileId, ProfileKind, ProfileMatch,
};
use crate::service::{
    DisplayService, NoopOverlay, NotificationOverlay, ServiceError, TokioClock, TransactionState,
};
use crate::test_support::MockBackend;
use crate::{APP_ID, fl};

#[derive(Debug, Clone, Copy)]
pub enum BackendMode {
    Wayland,
    Simulated(usize),
}

#[derive(Debug, Clone, Copy)]
pub struct Flags {
    pub backend: BackendMode,
}

type SharedService = Arc<Mutex<DisplayService>>;
type NotificationActions = Arc<StandardMutex<tokio::sync::broadcast::Receiver<NotificationAction>>>;

const DISPLAY_ICON: &str = "video-display-symbolic";
const INTERNAL_DISPLAY_ICON: &str = "laptop-symbolic";
const PROFILES_ICON: &str = "document-save-symbolic";

fn output_tab_icon(kind: OutputKind) -> &'static str {
    if kind == OutputKind::Internal {
        INTERNAL_DISPLAY_ICON
    } else {
        DISPLAY_ICON
    }
}

fn move_direction_icon(direction: MoveDirection) -> &'static str {
    match direction {
        MoveDirection::Left => "go-previous-symbolic",
        MoveDirection::Right => "go-next-symbolic",
        MoveDirection::Up => "go-up-symbolic",
        MoveDirection::Down => "go-down-symbolic",
    }
}

fn move_direction_label(direction: MoveDirection) -> String {
    match direction {
        MoveDirection::Left => fl!("move-left"),
        MoveDirection::Right => fl!("move-right"),
        MoveDirection::Up => fl!("move-up"),
        MoveDirection::Down => fl!("move-down"),
    }
}

fn orientation_radians(transform: Transform) -> f32 {
    match transform {
        Transform::Normal | Transform::Flipped => 0.0,
        Transform::Rotate90 | Transform::Flipped90 => -std::f32::consts::FRAC_PI_2,
        Transform::Rotate180 | Transform::Flipped180 => -std::f32::consts::PI,
        Transform::Rotate270 | Transform::Flipped270 => -3.0 * std::f32::consts::FRAC_PI_2,
    }
}

fn orientation_button(
    id: OutputId,
    configured: Transform,
    transform: Transform,
    degrees: &'static str,
) -> widget::button::Button<'static, Message> {
    let content = widget::row::with_capacity(2)
        .spacing(8)
        .align_y(Alignment::Center)
        .push(
            widget::icon::from_name(DISPLAY_ICON)
                .size(16)
                .icon()
                .rotation(Rotation::Floating(Radians(orientation_radians(transform)))),
        )
        .push(widget::text::body(degrees));

    widget::button::custom(content)
        .selected(configured == transform)
        .name(format!("{} {degrees}", fl!("orientation")))
        .on_press(Message::Transform(id, transform))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppPage {
    Displays,
    Profiles,
}

#[derive(Debug, Clone)]
pub enum Message {
    Ready(Result<ReadyState, String>),
    Select(OutputId),
    Toggle(OutputId, bool),
    Primary(OutputId),
    Resolution(OutputId, Option<PixelSize>),
    RefreshRate(OutputId, Option<u32>),
    Scale(OutputId, u16),
    Transform(OutputId, Transform),
    MoveSelected(OutputId, MoveDirection),
    Arrange(Vec<(OutputId, Point)>),
    DisplayFilter(widget::segmented_button::Entity),
    LayoutMode(widget::segmented_button::Entity),
    MirrorTab(widget::segmented_button::Entity),
    ToggleMirrorOutput(OutputId, bool),
    SelectMirrorSource(OutputId),
    AcceptMirror,
    CancelMirror,
    ConfirmDisableMirrorSource,
    CancelDisableMirrorSource,
    Apply,
    Applied(Result<ServiceSnapshot, (ServiceSnapshot, String)>),
    Keep,
    Kept(Result<ServiceSnapshot, String>),
    Revert,
    Reverted(Result<ServiceSnapshot, String>),
    Tick,
    Refreshed(Result<ServiceSnapshot, String>),
    Identify,
    IdentificationExpired(u64),
    WaylandOutput(OutputEvent, WlOutput),
    DismissError,
    PageTab(widget::segmented_button::Entity),
    ProfileNameChanged(String),
    RememberProfile,
    UseProfile(ProfileId),
    RenameProfile(ProfileId),
    DuplicateProfile(ProfileId),
    DeleteProfile(ProfileId),
    SetProfileAction(ProfileId, AutomationAction),
    ToggleProfileTrigger(ProfileId, AutomationTrigger, bool),
    RestoreHistory(usize),
    ImportProfile,
    ExportProfile(ProfileId, String),
    SetTopologyDebounce(u64),
    ProfileOperationFinished(Result<ServiceSnapshot, String>),
}

#[derive(Clone)]
pub struct ReadyState {
    service: SharedService,
    snapshot: ServiceSnapshot,
    notification_actions: Option<NotificationActions>,
}

impl std::fmt::Debug for ReadyState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ReadyState").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct ServiceSnapshot {
    observed: ObservedSnapshot,
    draft: ConfigurationDraft,
    transaction: TransactionState,
    confirmation_seconds_remaining: Option<u64>,
    profiles: Vec<ProfileViewModel>,
    history_count: usize,
    topology_debounce_ms: u64,
}

#[derive(Debug, Clone)]
struct ProfileViewModel {
    profile: DisplayProfile,
    matched: ProfileMatch,
}

pub struct DisplayApp {
    core: cosmic::Core,
    backend_mode: BackendMode,
    service: Option<SharedService>,
    observed: Option<ObservedSnapshot>,
    draft: Option<ConfigurationDraft>,
    draft_dirty: bool,
    display_filters: widget::segmented_button::MultiSelectModel,
    layout_modes: widget::segmented_button::SingleSelectModel,
    page_tabs: widget::segmented_button::SingleSelectModel,
    mirror_tabs: widget::segmented_button::SingleSelectModel,
    selected: Option<OutputId>,
    transaction: TransactionState,
    confirmation_seconds_remaining: Option<u64>,
    error: Option<String>,
    mirror_dialog: Option<MirrorDialogState>,
    disable_mirror_source_dialog: Option<DisableMirrorSourceDialogState>,
    identification_generation: u64,
    identification_deadline: Option<std::time::Instant>,
    identification_surfaces: Vec<(window::Id, String)>,
    wayland_outputs: WaylandOutputRegistry,
    profile_name: String,
    profiles: Vec<ProfileViewModel>,
    history_count: usize,
    topology_debounce_ms: u64,
    notification_actions: Option<NotificationActions>,
}

fn display_filter_model() -> widget::segmented_button::MultiSelectModel {
    widget::segmented_button::Model::builder()
        .insert(|button| {
            button
                .text(fl!("internal"))
                .data(OutputKind::Internal)
                .activate()
        })
        .insert(|button| {
            button
                .text(fl!("external"))
                .data(OutputKind::External)
                .activate()
        })
        .build()
}

fn layout_mode_model() -> widget::segmented_button::SingleSelectModel {
    widget::segmented_button::Model::builder()
        .insert(|button| button.text(fl!("mirror")).data(Preset::Mirror))
        .insert(|button| button.text(fl!("extend")).data(Preset::Extend).activate())
        .build()
}

fn page_tab_model() -> widget::segmented_button::SingleSelectModel {
    widget::segmented_button::Model::builder()
        .insert(|button| {
            button
                .text(fl!("displays-title"))
                .icon(widget::icon::from_name(DISPLAY_ICON).icon())
                .data(AppPage::Displays)
                .activate()
        })
        .insert(|button| {
            button
                .text(fl!("profiles-title"))
                .icon(widget::icon::from_name(PROFILES_ICON).icon())
                .data(AppPage::Profiles)
        })
        .build()
}

fn page_tab_entity(
    tabs: &widget::segmented_button::SingleSelectModel,
    page: AppPage,
) -> Option<widget::segmented_button::Entity> {
    tabs.iter()
        .find(|tab| tabs.data::<AppPage>(*tab) == Some(&page))
}

fn resolution_choices(modes: &[DisplayMode]) -> Vec<PixelSize> {
    let mut seen = BTreeSet::new();
    modes
        .iter()
        .filter_map(|mode| seen.insert(mode.size).then_some(mode.size))
        .collect()
}

fn refresh_rate_choices(modes: &[DisplayMode], resolution: PixelSize) -> Vec<u32> {
    let mut seen = BTreeSet::new();
    modes
        .iter()
        .filter(|mode| mode.size == resolution)
        .filter_map(|mode| {
            seen.insert(mode.refresh_millihz)
                .then_some(mode.refresh_millihz)
        })
        .collect()
}

fn configured_mode(modes: &[DisplayMode], selected: Option<ModeId>) -> Option<&DisplayMode> {
    selected.and_then(|id| modes.iter().find(|mode| mode.id == id))
}

fn mode_for_resolution(
    modes: &[DisplayMode],
    selected: Option<ModeId>,
    resolution: PixelSize,
) -> Option<ModeId> {
    let current = configured_mode(modes, selected);
    if current.is_some_and(|mode| mode.size == resolution) {
        return current.map(|mode| mode.id);
    }

    let current_refresh = current.map(|mode| mode.refresh_millihz);
    let candidates = || modes.iter().filter(|mode| mode.size == resolution);
    current_refresh
        .and_then(|refresh| {
            candidates()
                .find(|mode| mode.refresh_millihz == refresh && mode.preferred)
                .or_else(|| candidates().find(|mode| mode.refresh_millihz == refresh))
        })
        .or_else(|| {
            candidates()
                .filter(|mode| mode.preferred)
                .max_by_key(|mode| mode.refresh_millihz)
        })
        .or_else(|| candidates().max_by_key(|mode| mode.refresh_millihz))
        .map(|mode| mode.id)
}

fn mode_for_refresh_rate(
    modes: &[DisplayMode],
    selected: Option<ModeId>,
    refresh_millihz: u32,
) -> Option<ModeId> {
    let current = configured_mode(modes, selected)?;
    if current.refresh_millihz == refresh_millihz {
        return Some(current.id);
    }

    modes
        .iter()
        .find(|mode| {
            mode.size == current.size && mode.refresh_millihz == refresh_millihz && mode.preferred
        })
        .or_else(|| {
            modes
                .iter()
                .find(|mode| mode.size == current.size && mode.refresh_millihz == refresh_millihz)
        })
        .map(|mode| mode.id)
}

fn configuration_layout_mode(configuration: &DisplayConfiguration) -> Preset {
    if configuration
        .outputs
        .values()
        .any(|output| output.mirror_of.is_some())
    {
        Preset::Mirror
    } else {
        Preset::Extend
    }
}

fn configured_mirror_group(
    configuration: &DisplayConfiguration,
    output: OutputId,
) -> Option<MirrorGroup> {
    configured_mirror_groups(configuration)
        .into_iter()
        .find(|group| group.output_ids.contains(&output))
}

fn mirror_control_role(
    configuration: &DisplayConfiguration,
    output: OutputId,
) -> MirrorControlRole {
    configured_mirror_group(configuration, output).map_or(MirrorControlRole::Standalone, |group| {
        if group.source_output == output {
            MirrorControlRole::Source
        } else {
            MirrorControlRole::Target
        }
    })
}

fn mirror_tab_model(
    snapshot: &ObservedSnapshot,
    group: &MirrorGroup,
    selected: OutputId,
) -> widget::segmented_button::SingleSelectModel {
    let mut model = widget::segmented_button::Model::default();
    let ordered = std::iter::once(group.source_output).chain(
        group
            .output_ids
            .iter()
            .copied()
            .filter(|id| *id != group.source_output),
    );
    for id in ordered {
        let Some(output) = snapshot.outputs.get(&id) else {
            continue;
        };
        let number =
            display_number(snapshot, id).map_or_else(|| "—".into(), |value| value.to_string());
        let entity = model
            .insert()
            .text(format!("{number} · {}", crate::i18n::output_name(output)))
            .icon(widget::icon::from_name(output_tab_icon(output.kind)).icon())
            .data(id)
            .id();
        if id == selected {
            model.activate(entity);
        }
    }
    model
}

fn disable_mirror_source_request(
    configuration: &DisplayConfiguration,
    source: OutputId,
) -> Option<DisableMirrorSourceDialogState> {
    let group = configured_mirror_group(configuration, source)?;
    if group.source_output != source {
        return None;
    }
    let targets = group
        .output_ids
        .iter()
        .copied()
        .filter(|id| {
            *id != source
                && configuration
                    .outputs
                    .get(id)
                    .is_some_and(|output| output.enabled)
        })
        .collect::<Vec<_>>();
    (!targets.is_empty()).then_some(DisableMirrorSourceDialogState { source, targets })
}

fn disable_mirror_group(
    configuration: &mut DisplayConfiguration,
    state: &DisableMirrorSourceDialogState,
) -> bool {
    let mut changed = false;
    for id in std::iter::once(state.source).chain(state.targets.iter().copied()) {
        if let Some(output) = configuration.outputs.get_mut(&id) {
            changed |= output.enabled;
            output.enabled = false;
        }
    }
    changed
}

fn identification_has_expired(
    deadline: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    deadline.is_some_and(|deadline| now >= deadline)
}

fn identification_allowed(transaction: &TransactionState) -> bool {
    matches!(transaction, TransactionState::Idle)
}

fn layout_mode_entity(
    modes: &widget::segmented_button::SingleSelectModel,
    preset: Preset,
) -> Option<widget::segmented_button::Entity> {
    modes
        .iter()
        .find(|mode| modes.data::<Preset>(*mode) == Some(&preset))
}

fn sync_layout_mode(
    modes: &mut widget::segmented_button::SingleSelectModel,
    configuration: &DisplayConfiguration,
) {
    let expected = configuration_layout_mode(configuration);
    let mode = layout_mode_entity(modes, expected);
    if let Some(mode) = mode {
        modes.activate(mode);
    }
}

#[derive(Debug, Clone)]
struct MirrorDialogState {
    generation: crate::domain::SnapshotGeneration,
    selected: BTreeSet<OutputId>,
    source: Option<OutputId>,
    plan: Result<MirrorPlan, MirrorError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DisableMirrorSourceDialogState {
    source: OutputId,
    targets: Vec<OutputId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MirrorControlRole {
    Source,
    Target,
    Standalone,
}

impl MirrorDialogState {
    fn generation(&self) -> crate::domain::SnapshotGeneration {
        self.generation
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MirrorProposalError {
    Stale,
}

fn preferred_active_mirror_group(
    groups: &[MirrorGroup],
    selected_output: Option<OutputId>,
) -> Option<&MirrorGroup> {
    selected_output
        .and_then(|id| groups.iter().find(|group| group.output_ids.contains(&id)))
        .or_else(|| {
            if groups.len() == 1 {
                groups.first()
            } else {
                None
            }
        })
}

fn prepare_mirror_dialog(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    selected_output: Option<OutputId>,
) -> MirrorDialogState {
    let active_groups = active_mirror_groups(configuration)
        .into_iter()
        .filter(|group| {
            group.output_ids.iter().all(|id| {
                snapshot
                    .outputs
                    .get(id)
                    .is_some_and(|output| output.enabled)
            })
        })
        .collect::<Vec<_>>();
    let active_group = preferred_active_mirror_group(&active_groups, selected_output);
    if let Some(group) = active_group {
        let mut dialog = MirrorDialogState {
            generation: snapshot.generation,
            selected: group.output_ids.clone(),
            source: Some(group.source_output),
            plan: Err(MirrorError::TooFewOutputs),
        };
        update_mirror_plan(snapshot, configuration, &mut dialog);
        return dialog;
    }

    let initial = selected_output
        .filter(|id| {
            snapshot
                .outputs
                .get(id)
                .is_some_and(|output| output.enabled)
                && configuration
                    .outputs
                    .get(id)
                    .is_some_and(|output| output.enabled)
        })
        .or(configuration.xwayland_primary.filter(|id| {
            configuration
                .outputs
                .get(id)
                .is_some_and(|output| output.enabled)
        }))
        .or_else(|| {
            configuration
                .outputs
                .iter()
                .find_map(|(&id, output)| output.enabled.then_some(id))
        });
    let selected = initial.into_iter().collect();
    let mut dialog = MirrorDialogState {
        generation: snapshot.generation,
        selected,
        source: initial,
        plan: Err(MirrorError::TooFewOutputs),
    };
    update_mirror_plan(snapshot, configuration, &mut dialog);
    dialog
}

fn update_mirror_plan(
    snapshot: &ObservedSnapshot,
    configuration: &DisplayConfiguration,
    dialog: &mut MirrorDialogState,
) {
    if !dialog
        .source
        .is_some_and(|id| dialog.selected.contains(&id))
    {
        dialog.source = dialog.selected.first().copied();
    }
    dialog.plan = plan_mirror(
        snapshot,
        configuration,
        &MirrorRequest {
            output_ids: dialog.selected.iter().copied().collect(),
            preferred_source: dialog.source,
        },
    );
}

fn accept_mirror_proposal(
    snapshot: &ObservedSnapshot,
    configuration: &mut DisplayConfiguration,
    modes: &mut widget::segmented_button::SingleSelectModel,
    proposal: MirrorDialogState,
) -> Result<bool, MirrorProposalError> {
    if proposal.generation != snapshot.generation {
        return Err(MirrorProposalError::Stale);
    }
    let Ok(plan) = proposal.plan else {
        return Ok(false);
    };
    let changed = *configuration != plan.configuration;
    if changed {
        tracing::info!(
            source = ?plan.source_output,
            outputs = ?plan.output_ids,
            "accepted explicit mirror plan into display draft"
        );
        *configuration = plan.configuration;
    } else {
        tracing::debug!(
            source = ?plan.source_output,
            outputs = ?plan.output_ids,
            "closed unchanged explicit mirror plan"
        );
    }
    if let Some(mirror) = layout_mode_entity(modes, Preset::Mirror) {
        modes.activate(mirror);
    }
    Ok(changed)
}

fn mirror_error_message(snapshot: &ObservedSnapshot, error: &MirrorError) -> String {
    match error {
        MirrorError::TooFewOutputs => fl!("mirror-error-too-few"),
        MirrorError::DuplicateOutput(_) => fl!("mirror-error-duplicate"),
        MirrorError::UnknownOutput(id) => fl!(
            "mirror-error-unknown",
            display = validation_output_name(snapshot, *id)
        ),
        MirrorError::DisabledOutput(id) => fl!(
            "mirror-error-disabled",
            display = validation_output_name(snapshot, *id)
        ),
        MirrorError::InvalidSource(_) => fl!("mirror-error-source"),
        MirrorError::UnsupportedMirroring => fl!("mirror-error-unsupported"),
        MirrorError::UnsupportedOutput(id) => fl!(
            "mirror-error-output-unsupported",
            display = validation_output_name(snapshot, *id)
        ),
        MirrorError::PartialExistingGroup => fl!("mirror-error-partial-group"),
        MirrorError::InvalidConfiguration(issues) => fl!(
            "mirror-error-invalid",
            reason = issues.first().map_or_else(
                || fl!("invalid-configuration"),
                |issue| validation_issue_message(snapshot, issue)
            )
        ),
    }
}

fn mirror_output_change_lines(
    snapshot: &ObservedSnapshot,
    current: &DisplayConfiguration,
    candidate: &DisplayConfiguration,
    id: OutputId,
) -> Vec<String> {
    let (Some(before), Some(after)) = (current.outputs.get(&id), candidate.outputs.get(&id)) else {
        return Vec::new();
    };
    let mut changes = Vec::new();
    if before.mirror_of != after.mirror_of
        && let Some(source) = after.mirror_of
    {
        changes.push(fl!(
            "mirror-change-source",
            source = validation_output_name(snapshot, source)
        ));
    }
    changes
}

fn select_layout_mode(
    snapshot: &ObservedSnapshot,
    configuration: &mut DisplayConfiguration,
    modes: &mut widget::segmented_button::SingleSelectModel,
    mode: widget::segmented_button::Entity,
) -> Result<bool, ValidationIssue> {
    if modes.is_active(mode) {
        return Ok(false);
    }
    let Some(preset) = modes.data::<Preset>(mode).copied() else {
        return Ok(false);
    };
    let candidate = match preset {
        Preset::Extend => extend_configuration(snapshot, configuration)?,
        Preset::Mirror => return Ok(false),
    };
    if let Some(issue) = validate(snapshot, &candidate).into_iter().next() {
        return Err(issue);
    }
    *configuration = candidate;
    modes.activate(mode);
    Ok(true)
}

fn output_visibility(
    filters: &widget::segmented_button::MultiSelectModel,
) -> crate::arrangement::OutputVisibility {
    let mut visibility = crate::arrangement::OutputVisibility {
        internal: false,
        external: false,
    };
    for filter in filters.active() {
        match filters.data::<OutputKind>(filter) {
            Some(OutputKind::Internal) => visibility.internal = true,
            Some(OutputKind::External | OutputKind::Unknown) => visibility.external = true,
            None => {}
        }
    }
    visibility
}

fn visible_selection(
    snapshot: &ObservedSnapshot,
    selected: Option<OutputId>,
    visibility: crate::arrangement::OutputVisibility,
) -> Option<OutputId> {
    selected
        .filter(|id| {
            snapshot
                .outputs
                .get(id)
                .is_some_and(|output| visibility.includes(output.kind))
        })
        .or_else(|| {
            snapshot
                .outputs
                .iter()
                .find_map(|(&id, output)| visibility.includes(output.kind).then_some(id))
        })
}

fn movable_selection(
    configuration: &DisplayConfiguration,
    selected: Option<OutputId>,
) -> Option<OutputId> {
    selected.filter(|id| {
        configuration.outputs.get(id).is_some_and(|output| {
            output.enabled && mirror_control_role(configuration, *id) != MirrorControlRole::Target
        })
    })
}

impl DisplayApp {
    async fn initialize(mode: BackendMode) -> Result<ReadyState, String> {
        let backend: Arc<dyn OutputBackend> = match mode {
            BackendMode::Simulated(outputs) => Arc::new(MockBackend::new(outputs)),
            BackendMode::Wayland => Arc::new(
                WaylandBackend::connect()
                    .await
                    .map_err(|error| format!("{error}. {}", fl!("try-simulation")))?,
            ),
        };
        let store: Arc<dyn crate::persistence::ConfigurationStore> = match mode {
            BackendMode::Simulated(_) => Arc::new(MemoryConfigurationStore::default()),
            BackendMode::Wayland => Arc::new(
                FileConfigurationStore::for_current_user().map_err(|error| error.to_string())?,
            ),
        };
        let (overlay, notification_actions): (
            Arc<dyn NotificationOverlay>,
            Option<NotificationActions>,
        ) = match mode {
            BackendMode::Wayland => match PortalNotificationOverlay::connect().await {
                Ok(portal) => {
                    let receiver = Arc::new(StandardMutex::new(portal.subscribe()));
                    (Arc::new(portal), Some(receiver))
                }
                Err(error) => {
                    tracing::warn!(%error, "desktop notifications are unavailable");
                    (Arc::new(NoopOverlay), None)
                }
            },
            BackendMode::Simulated(_) => (Arc::new(NoopOverlay), None),
        };
        let service = DisplayService::new(backend, store, Arc::new(TokioClock::default()), overlay)
            .await
            .map_err(|error| error.to_string())?;
        let snapshot = service_snapshot(&service);
        Ok(ReadyState {
            service: Arc::new(Mutex::new(service)),
            snapshot,
            notification_actions,
        })
    }

    fn replace_snapshot(&mut self, snapshot: ServiceSnapshot) {
        self.invalidate_mirror_dialog(snapshot.observed.generation);
        self.disable_mirror_source_dialog = None;
        self.observed = Some(snapshot.observed);
        self.draft = Some(snapshot.draft);
        self.refresh_draft_dirty();
        self.transaction = snapshot.transaction;
        self.confirmation_seconds_remaining = snapshot.confirmation_seconds_remaining;
        self.profiles = snapshot.profiles;
        self.history_count = snapshot.history_count;
        self.topology_debounce_ms = snapshot.topology_debounce_ms;
        self.sync_layout_mode();
        self.ensure_valid_selection();
    }

    fn refresh_snapshot(&mut self, snapshot: ServiceSnapshot) {
        self.invalidate_mirror_dialog(snapshot.observed.generation);
        if self
            .observed
            .as_ref()
            .is_some_and(|observed| observed.generation != snapshot.observed.generation)
        {
            self.disable_mirror_source_dialog = None;
        }
        let previous_observed = self.observed.take();
        if self.draft_dirty {
            if let Some(draft) = &mut self.draft {
                rebase_draft(
                    draft,
                    &snapshot.draft,
                    previous_observed.as_ref(),
                    &snapshot.observed,
                );
            } else {
                self.draft = Some(snapshot.draft);
                self.draft_dirty = false;
            }
        } else {
            self.draft = Some(snapshot.draft);
        }
        self.observed = Some(snapshot.observed);
        self.refresh_draft_dirty();
        self.transaction = snapshot.transaction;
        self.confirmation_seconds_remaining = snapshot.confirmation_seconds_remaining;
        self.profiles = snapshot.profiles;
        self.history_count = snapshot.history_count;
        self.topology_debounce_ms = snapshot.topology_debounce_ms;
        self.sync_layout_mode();
        self.ensure_valid_selection();
    }

    fn refresh_draft_dirty(&mut self) {
        self.draft_dirty = draft_has_changes(self.observed.as_ref(), self.draft.as_ref());
    }

    fn invalidate_mirror_dialog(&mut self, generation: crate::domain::SnapshotGeneration) {
        if self
            .mirror_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.generation() != generation)
        {
            self.mirror_dialog = None;
            self.error = Some(fl!("outputs-changed"));
        }
    }

    fn sync_layout_mode(&mut self) {
        if let Some(draft) = &self.draft {
            sync_layout_mode(&mut self.layout_modes, &draft.configuration);
        }
    }

    fn current_page(&self) -> AppPage {
        self.page_tabs
            .active_data::<AppPage>()
            .copied()
            .unwrap_or(AppPage::Displays)
    }

    fn show_page(&mut self, page: AppPage) {
        if let Some(tab) = page_tab_entity(&self.page_tabs, page) {
            self.page_tabs.activate(tab);
        }
    }

    fn sync_mirror_tabs(&mut self) {
        self.mirror_tabs = self
            .observed
            .as_ref()
            .zip(self.draft.as_ref())
            .zip(self.selected)
            .and_then(|((snapshot, draft), selected)| {
                configured_mirror_group(&draft.configuration, selected)
                    .map(|group| mirror_tab_model(snapshot, &group, selected))
            })
            .unwrap_or_default();
    }

    fn ensure_valid_selection(&mut self) {
        let visibility = output_visibility(&self.display_filters);
        self.selected = self
            .observed
            .as_ref()
            .and_then(|snapshot| visible_selection(snapshot, self.selected, visibility));
        self.sync_mirror_tabs();
    }

    fn identification_ready(&self) -> bool {
        if !identification_allowed(&self.transaction) {
            return false;
        }
        if matches!(self.backend_mode, BackendMode::Simulated(_)) {
            return true;
        }
        self.observed
            .as_ref()
            .is_some_and(|snapshot| self.wayland_outputs.targets(snapshot).is_ok())
    }

    fn editing_allowed(&self) -> bool {
        transaction_is_recoverable(&self.transaction)
    }

    fn output_controls(&self, id: OutputId) -> Element<'_, Message> {
        let Some(snapshot) = &self.observed else {
            return widget::text::body(fl!("loading")).into();
        };
        let Some(draft) = &self.draft else {
            return widget::container(widget::text::title3(fl!("loading")))
                .center(Length::Fill)
                .into();
        };
        let output = &snapshot.outputs[&id];
        let configured = &draft.configuration.outputs[&id];
        let enabled = widget::settings::item(
            fl!("enabled"),
            widget::toggler(configured.enabled).on_toggle(move |value| Message::Toggle(id, value)),
        );
        let settings: Element<'_, Message> = if mirror_control_role(&draft.configuration, id)
            == MirrorControlRole::Target
        {
            widget::settings::section()
                .title(crate::i18n::output_name(output))
                .add(enabled)
                .into()
        } else {
            let current_mode = configured_mode(&output.modes, configured.mode);
            let resolutions = resolution_choices(&output.modes);
            let selected_resolution = current_mode.map(|mode| mode.size);
            let resolution_index = selected_resolution
                .and_then(|selected| resolutions.iter().position(|size| *size == selected));
            let resolution_labels = resolutions
                .iter()
                .map(|size| format!("{} × {}", size.width, size.height))
                .collect::<Vec<_>>();
            let resolution_values = resolutions.clone();
            let resolution: Element<'_, Message> = if resolution_labels.is_empty() {
                widget::text::body(fl!("mode-unavailable")).into()
            } else {
                widget::dropdown(resolution_labels, resolution_index, move |index| {
                    Message::Resolution(id, resolution_values.get(index).copied())
                })
                .into()
            };

            let refresh_rates = selected_resolution.map_or_else(Vec::new, |resolution| {
                refresh_rate_choices(&output.modes, resolution)
            });
            let refresh_rate_index = current_mode.and_then(|current| {
                refresh_rates
                    .iter()
                    .position(|refresh| *refresh == current.refresh_millihz)
            });
            let refresh_rate_labels = refresh_rates
                .iter()
                .map(|refresh| format!("{:.2} Hz", f64::from(*refresh) / 1_000.0))
                .collect::<Vec<_>>();
            let refresh_rate_values = refresh_rates.clone();
            let refresh_rate: Element<'_, Message> = if refresh_rate_labels.is_empty() {
                widget::text::body(fl!("mode-unavailable")).into()
            } else {
                widget::dropdown(refresh_rate_labels, refresh_rate_index, move |index| {
                    Message::RefreshRate(id, refresh_rate_values.get(index).copied())
                })
                .into()
            };
            let scale_row = widget::row::with_capacity(6)
                .spacing(8)
                .align_y(Alignment::Center)
                .push(widget::text::body(fl!("scale")))
                .push(widget::button::text("100%").on_press(Message::Scale(id, 1_000)))
                .push(widget::button::text("125%").on_press(Message::Scale(id, 1_250)))
                .push(widget::button::text("150%").on_press(Message::Scale(id, 1_500)))
                .push(widget::button::text("200%").on_press(Message::Scale(id, 2_000)));
            let orientation = widget::row::with_capacity(5)
                .spacing(8)
                .align_y(Alignment::Center)
                .push(widget::text::body(fl!("orientation")))
                .push(orientation_button(
                    id,
                    configured.transform,
                    Transform::Normal,
                    "0°",
                ))
                .push(orientation_button(
                    id,
                    configured.transform,
                    Transform::Rotate90,
                    "90°",
                ))
                .push(orientation_button(
                    id,
                    configured.transform,
                    Transform::Rotate180,
                    "180°",
                ))
                .push(orientation_button(
                    id,
                    configured.transform,
                    Transform::Rotate270,
                    "270°",
                ));
            widget::settings::section()
                .title(crate::i18n::output_name(output))
                .add(enabled)
                .add(widget::settings::item(fl!("resolution"), resolution))
                .add(widget::settings::item(fl!("refresh-rate"), refresh_rate))
                .add(widget::settings::item(
                    fl!("manufacturer-model"),
                    widget::text::body(
                        crate::i18n::manufacturer_model_name(output).unwrap_or_else(|| "—".into()),
                    ),
                ))
                .add(widget::settings::item(
                    fl!("position"),
                    widget::text::body(format!(
                        "{}, {}",
                        configured.position.x, configured.position.y
                    )),
                ))
                .add(scale_row)
                .add(orientation)
                .add(widget::button::text(fl!("make-primary")).on_press(Message::Primary(id)))
                .into()
        };
        if configured_mirror_group(&draft.configuration, id).is_some() {
            widget::column::with_capacity(2)
                .spacing(12)
                .push(
                    widget::tab_bar::horizontal(&self.mirror_tabs)
                        .button_spacing(8)
                        .on_activate(Message::MirrorTab)
                        .width(Length::Shrink),
                )
                .push(settings)
                .into()
        } else {
            settings
        }
    }

    fn profiles_view(&self) -> Element<'_, Message> {
        let name = widget::text_input(fl!("profile-name"), &self.profile_name)
            .on_input(Message::ProfileNameChanged);
        let remember = widget::button::suggested(fl!("profile-remember"));
        let remember = if self.profile_name.trim().is_empty() {
            remember
        } else {
            remember.on_press(Message::RememberProfile)
        };
        let mut content = widget::column::with_capacity(self.profiles.len() + 6)
            .spacing(16)
            .padding(24)
            .push(widget::text::title1(fl!("profiles-title")))
            .push(widget::text::body(fl!("profiles-description")))
            .push(
                widget::row::with_capacity(2)
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .push(name)
                    .push(remember),
            )
            .push(widget::button::text(fl!("profile-import")).on_press(Message::ImportProfile))
            .push(widget::text::caption(fl!("profile-export-privacy")))
            .push(widget::text::caption(fl!("profile-debounce")))
            .push(
                widget::flex_row(
                    [500_u64, 1_500, 3_000]
                        .into_iter()
                        .map(|milliseconds| {
                            let label = format!("{milliseconds} ms");
                            if self.topology_debounce_ms == milliseconds {
                                widget::button::suggested(label).into()
                            } else {
                                widget::button::text(label)
                                    .on_press(Message::SetTopologyDebounce(milliseconds))
                                    .into()
                            }
                        })
                        .collect::<Vec<Element<'_, Message>>>(),
                )
                .spacing(8),
            );
        if let Some(error) = &self.error {
            content = content.push(
                widget::row::with_capacity(2)
                    .spacing(8)
                    .push(widget::text::body(error.clone()))
                    .push(widget::button::text(fl!("close")).on_press(Message::DismissError)),
            );
        }

        if self.profiles.is_empty() {
            content = content.push(widget::text::body(fl!("profiles-empty")));
        }
        for view in &self.profiles {
            let id = view.profile.id;
            let kind = match view.profile.kind {
                ProfileKind::Manual => fl!("profile-kind-manual"),
                ProfileKind::Learned => fl!("profile-kind-learned"),
            };
            let match_label = profile_match_label(&view.matched);
            let mut topology = widget::column::with_capacity(view.profile.outputs.len() + 2)
                .spacing(4)
                .push(widget::text::caption(format!("{kind} · {match_label}")));
            for role in &view.profile.outputs {
                let mode = role.configuration.mode.map_or_else(
                    || fl!("profile-mode-adapt"),
                    |mode| {
                        format!(
                            "{}×{} @ {:.2} Hz",
                            mode.size.width,
                            mode.size.height,
                            f64::from(mode.refresh_millihz) / 1_000.0
                        )
                    },
                );
                topology = topology.push(widget::text::caption(format!(
                    "{} · {mode} · {}%, ({}, {}){}",
                    role.label,
                    role.configuration.scale.thousandths() / 10,
                    role.configuration.position.x,
                    role.configuration.position.y,
                    role.configuration
                        .mirror_role
                        .map_or_else(String::new, |_| format!(" · {}", fl!("mirror")))
                )));
            }
            for reason in &view.matched.reasons {
                let role = view
                    .profile
                    .outputs
                    .iter()
                    .find(|role| role.id == reason.role)
                    .map_or_else(
                        || fl!("display-number", number = reason.role.0),
                        |role| role.label.clone(),
                    );
                let output = self
                    .observed
                    .as_ref()
                    .and_then(|snapshot| snapshot.outputs.get(&reason.output))
                    .map_or_else(
                        || fl!("display-number", number = reason.output.0),
                        crate::i18n::output_name,
                    );
                let evidence = reason
                    .evidence
                    .iter()
                    .map(|evidence| profile_evidence_label(evidence))
                    .collect::<Vec<_>>()
                    .join(", ");
                topology = topology.push(widget::text::caption(fl!(
                    "profile-match-reason",
                    role = role,
                    output = output,
                    score = reason.score,
                    evidence = evidence
                )));
            }
            for adaptation in &view.matched.adaptations {
                topology =
                    topology.push(widget::text::caption(profile_adaptation_label(adaptation)));
            }

            let use_button = widget::button::suggested(fl!("profile-use"));
            let use_button = if view.matched.candidate.is_some()
                && view.matched.validation.is_empty()
                && transaction_is_recoverable(&self.transaction)
            {
                use_button.on_press(Message::UseProfile(id))
            } else {
                use_button
            };
            let actions = widget::flex_row(vec![
                use_button.into(),
                widget::button::text(fl!("profile-rename"))
                    .on_press(Message::RenameProfile(id))
                    .into(),
                widget::button::text(fl!("profile-duplicate"))
                    .on_press(Message::DuplicateProfile(id))
                    .into(),
                widget::button::text(fl!("profile-delete"))
                    .on_press(Message::DeleteProfile(id))
                    .into(),
                widget::button::text(fl!("profile-export"))
                    .on_press(Message::ExportProfile(id, view.profile.name.clone()))
                    .into(),
            ])
            .spacing(8);
            let automation = widget::flex_row(vec![
                automation_button(
                    id,
                    view.profile.action,
                    AutomationAction::ApplyAutomatically,
                    fl!("profile-action-auto"),
                ),
                automation_button(
                    id,
                    view.profile.action,
                    AutomationAction::Ask,
                    fl!("profile-action-ask"),
                ),
                automation_button(
                    id,
                    view.profile.action,
                    AutomationAction::DoNothing,
                    fl!("profile-action-none"),
                ),
            ])
            .spacing(8);
            let triggers = widget::flex_row(
                [
                    (
                        AutomationTrigger::StableStartup,
                        fl!("profile-trigger-startup"),
                    ),
                    (
                        AutomationTrigger::Connected,
                        fl!("profile-trigger-connected"),
                    ),
                    (
                        AutomationTrigger::Disconnected,
                        fl!("profile-trigger-disconnected"),
                    ),
                    (
                        AutomationTrigger::DockConnected,
                        fl!("profile-trigger-dock-connected"),
                    ),
                    (
                        AutomationTrigger::DockDisconnected,
                        fl!("profile-trigger-dock-disconnected"),
                    ),
                    (
                        AutomationTrigger::AnyTopologyChange,
                        fl!("profile-trigger-any"),
                    ),
                ]
                .into_iter()
                .map(|(trigger, label)| {
                    let active = view.profile.triggers.contains(&trigger);
                    let button = if active {
                        widget::button::suggested(label)
                    } else {
                        widget::button::text(label)
                    };
                    button
                        .on_press(Message::ToggleProfileTrigger(id, trigger, !active))
                        .into()
                })
                .collect::<Vec<Element<'_, Message>>>(),
            )
            .spacing(8);
            let card = widget::container(
                widget::column::with_capacity(7)
                    .spacing(8)
                    .push(widget::text::title3(view.profile.name.clone()))
                    .push(topology)
                    .push(widget::text::caption(fl!("profile-automation")))
                    .push(automation)
                    .push(widget::text::caption(fl!("profile-triggers")))
                    .push(triggers)
                    .push(actions),
            )
            .padding(16)
            .width(Length::Fill)
            .class(cosmic::theme::Container::Card);
            content = content.push(card);
        }

        if self.history_count > 1 {
            let mut history = widget::row::with_capacity(self.history_count).spacing(8);
            for index in 1..self.history_count {
                history = history.push(
                    widget::button::text(format!("{} {index}", fl!("profile-history-entry")))
                        .on_press(Message::RestoreHistory(index)),
                );
            }
            content = content
                .push(widget::text::title3(fl!("profile-history")))
                .push(history);
        }
        widget::scrollable(content).height(Length::Fill).into()
    }

    fn dismiss_identification(&mut self) -> Task<Message> {
        self.identification_deadline = None;
        Task::batch(
            self.identification_surfaces
                .drain(..)
                .map(|(id, _)| hide_surface(id)),
        )
    }

    fn identify_displays(&mut self) -> Task<Message> {
        let mut tasks = vec![self.dismiss_identification()];
        self.identification_generation = self.identification_generation.saturating_add(1);
        let generation = self.identification_generation;

        if !identification_allowed(&self.transaction) {
            self.error = Some(fl!("identify-unavailable"));
        } else if matches!(self.backend_mode, BackendMode::Simulated(_)) {
            self.error = Some(fl!("identify-simulation"));
        } else {
            let Some(snapshot) = &self.observed else {
                return Task::batch(tasks);
            };
            let targets = match self.wayland_outputs.targets(snapshot) {
                Ok(targets) => targets,
                Err(error) => {
                    tracing::warn!(%error, "cannot match every active display for identification");
                    self.error = Some(fl!("identify-unavailable"));
                    return Task::batch(tasks);
                }
            };
            self.error = None;
            for target in targets {
                let id = window::Id::unique();
                self.identification_surfaces
                    .push((id, target.connector.clone()));
                tasks.push(show_surface(id, target));
            }
            self.identification_deadline =
                Some(std::time::Instant::now() + IDENTIFICATION_DURATION);
        }

        tasks.push(
            cosmic::iced::Task::perform(
                async move {
                    tokio::time::sleep(IDENTIFICATION_DURATION).await;
                    generation
                },
                Message::IdentificationExpired,
            )
            .map(cosmic::Action::App),
        );
        Task::batch(tasks)
    }
}

impl cosmic::Application for DisplayApp {
    type Executor = cosmic::executor::Default;
    type Flags = Flags;
    type Message = Message;

    const APP_ID: &'static str = APP_ID;

    fn core(&self) -> &cosmic::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::Core {
        &mut self.core
    }

    fn init(mut core: cosmic::Core, flags: Self::Flags) -> (Self, Task<Message>) {
        disable_layer_surface_corner_hints(&mut core);
        (
            Self {
                core,
                backend_mode: flags.backend,
                service: None,
                observed: None,
                draft: None,
                draft_dirty: false,
                display_filters: display_filter_model(),
                layout_modes: layout_mode_model(),
                page_tabs: page_tab_model(),
                mirror_tabs: widget::segmented_button::Model::default(),
                selected: None,
                transaction: TransactionState::Idle,
                confirmation_seconds_remaining: None,
                error: None,
                mirror_dialog: None,
                disable_mirror_source_dialog: None,
                identification_generation: 0,
                identification_deadline: None,
                identification_surfaces: Vec::new(),
                wayland_outputs: WaylandOutputRegistry::default(),
                profile_name: String::new(),
                profiles: Vec::new(),
                history_count: 0,
                notification_actions: None,
                topology_debounce_ms: 1_500,
            },
            cosmic::iced::Task::perform(Self::initialize(flags.backend), Message::Ready)
                .map(cosmic::Action::App),
        )
    }

    fn dialog(&self) -> Option<Element<'_, Message>> {
        if let Some(state) = &self.disable_mirror_source_dialog {
            let snapshot = self.observed.as_ref()?;
            let source = validation_output_name(snapshot, state.source);
            let targets = state.targets.iter().fold(
                widget::column::with_capacity(state.targets.len()).spacing(4),
                |column, &id| {
                    column.push(widget::text::body(format!(
                        "• {}",
                        validation_output_name(snapshot, id)
                    )))
                },
            );
            return Some(
                widget::dialog()
                    .title(fl!("mirror-disable-source-title"))
                    .body(fl!("mirror-disable-source-body", source = source))
                    .control(targets)
                    .primary_action(
                        widget::button::destructive(fl!("mirror-disable-source-confirm"))
                            .on_press(Message::ConfirmDisableMirrorSource),
                    )
                    .secondary_action(
                        widget::button::text(fl!("cancel"))
                            .on_press(Message::CancelDisableMirrorSource),
                    )
                    .into(),
            );
        }
        let state = self.mirror_dialog.as_ref()?;
        let snapshot = self.observed.as_ref()?;
        let current = &self.draft.as_ref()?.configuration;
        let primary = if state.plan.is_ok() {
            widget::button::suggested(fl!("mirror-use-settings")).on_press(Message::AcceptMirror)
        } else {
            widget::button::suggested(fl!("mirror-use-settings"))
        };
        let mut dialog = widget::dialog()
            .title(fl!("mirror-dialog-title"))
            .body(fl!("mirror-dialog-body"))
            .primary_action(primary)
            .secondary_action(widget::button::text(fl!("cancel")).on_press(Message::CancelMirror));

        let mut choices = widget::column::with_capacity(snapshot.outputs.len()).spacing(8);
        for (&id, output) in &snapshot.outputs {
            if !output.enabled
                || !current
                    .outputs
                    .get(&id)
                    .is_some_and(|configured| configured.enabled)
            {
                continue;
            }
            let selected = state.selected.contains(&id);
            let source_button = if state.source == Some(id) {
                widget::button::suggested(fl!("mirror-source-selected"))
            } else if selected {
                widget::button::text(fl!("mirror-make-source"))
                    .on_press(Message::SelectMirrorSource(id))
            } else {
                widget::button::text(fl!("mirror-make-source"))
            };
            choices = choices.push(
                widget::row::with_capacity(3)
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .push(
                        widget::toggler(selected)
                            .on_toggle(move |value| Message::ToggleMirrorOutput(id, value)),
                    )
                    .push(widget::text::body(crate::i18n::output_name(output)))
                    .push(source_button),
            );
        }
        dialog = dialog.control(choices);

        match &state.plan {
            Ok(plan) => {
                dialog = dialog.control(widget::text::body(fl!("mirror-settings-preserved")));
                for &id in &plan.output_ids {
                    let changes =
                        mirror_output_change_lines(snapshot, current, &plan.configuration, id);
                    if changes.is_empty() {
                        continue;
                    }
                    let mut output_changes = widget::column::with_capacity(changes.len() + 1)
                        .spacing(4)
                        .push(widget::text::title4(validation_output_name(snapshot, id)));
                    for change in changes {
                        output_changes = output_changes.push(widget::text::body(change));
                    }
                    dialog = dialog.control(output_changes);
                }
            }
            Err(error) => {
                dialog = dialog.control(widget::text::body(mirror_error_message(snapshot, error)));
            }
        }
        Some(dialog.into())
    }

    fn view(&self) -> Element<'_, Message> {
        let Some(snapshot) = &self.observed else {
            let message = self.error.clone().unwrap_or_else(|| fl!("loading"));
            return widget::container(widget::text::title3(message))
                .center(Length::Fill)
                .into();
        };
        let Some(draft) = &self.draft else {
            return widget::container(widget::text::title3(fl!("loading")))
                .center(Length::Fill)
                .into();
        };
        let navigation = widget::tab_bar::horizontal(&self.page_tabs)
            .button_spacing(8)
            .on_activate(Message::PageTab)
            .width(Length::Fill);
        if self.current_page() == AppPage::Profiles {
            return widget::column::with_capacity(2)
                .padding([12, 0])
                .push(widget::container(navigation).padding([0, 24]))
                .push(self.profiles_view())
                .height(Length::Fill)
                .into();
        }
        let layout = widget::Canvas::new(crate::arrangement::Arrangement {
            snapshot,
            configuration: &draft.configuration,
            visibility: output_visibility(&self.display_filters),
            selected: self.selected,
        })
        .width(Length::Fill)
        .height(Length::Fixed(280.0));
        let display_filters = widget::segmented_control::horizontal(&self.display_filters)
            .on_activate(Message::DisplayFilter);
        let layout_modes = widget::segmented_control::horizontal(&self.layout_modes)
            .on_activate(Message::LayoutMode);
        let mut preset_controls: Vec<Element<'_, Message>> =
            vec![display_filters.into(), layout_modes.into()];
        if configuration_layout_mode(&draft.configuration) == Preset::Mirror
            && let Some(mirror) = layout_mode_entity(&self.layout_modes, Preset::Mirror)
        {
            preset_controls.push(
                widget::button::text(fl!("mirror-configure"))
                    .on_press(Message::LayoutMode(mirror))
                    .into(),
            );
        }
        let presets = widget::flex_row(preset_controls)
            .spacing(8)
            .align_items(Alignment::Center)
            .width(Length::Fill);
        let identify = widget::button::text(fl!("identify"));
        let identify: Element<'_, Message> = if self.identification_ready() {
            identify.on_press(Message::Identify).into()
        } else {
            identify.into()
        };
        let identify_row = widget::row::with_capacity(2)
            .push(widget::space::horizontal())
            .push(identify);
        let arrangement_panel = widget::container(
            widget::column::with_capacity(4)
                .spacing(8)
                .push(presets)
                .push(widget::text::body(fl!("drag-hint")))
                .push(layout)
                .push(identify_row),
        )
        .padding([12, 16])
        .width(Length::Fill)
        .class(cosmic::theme::Container::Card);
        let nudge = movable_selection(&draft.configuration, self.selected).map(|id| {
            [
                MoveDirection::Left,
                MoveDirection::Right,
                MoveDirection::Up,
                MoveDirection::Down,
            ]
            .into_iter()
            .fold(
                widget::row::with_capacity(5)
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .push(widget::text::body(fl!("keyboard-position"))),
                |row, direction| {
                    let label = move_direction_label(direction);
                    row.push(
                        widget::button::icon(
                            widget::icon::from_name(move_direction_icon(direction)).size(16),
                        )
                        .tooltip(label.clone())
                        .name(label)
                        .on_press(Message::MoveSelected(id, direction)),
                    )
                },
            )
        });
        let validation = self
            .draft
            .as_ref()
            .map(|draft| validate(snapshot, &draft.configuration))
            .unwrap_or_default();
        let status: Element<'_, Message> = match &self.transaction {
            TransactionState::AwaitingConfirmation { .. } => {
                let seconds = self
                    .confirmation_seconds_remaining
                    .map_or_else(|| "—".to_string(), |seconds| seconds.to_string());
                widget::row::with_capacity(3)
                    .spacing(12)
                    .push(widget::text::body(format!(
                        "{} {seconds} {}",
                        fl!("confirm-countdown"),
                        fl!("seconds")
                    )))
                    .push(widget::button::suggested(fl!("keep-changes")).on_press(Message::Keep))
                    .push(widget::button::destructive(fl!("revert")).on_press(Message::Revert))
                    .into()
            }
            TransactionState::Testing { .. }
            | TransactionState::Applying { .. }
            | TransactionState::Reverting { .. } => widget::text::body(fl!("applying")).into(),
            TransactionState::Idle | TransactionState::Failed(_) => {
                let button = widget::button::suggested(fl!("apply"));
                if apply_is_available(&self.transaction, self.draft_dirty, &validation) {
                    button.on_press(Message::Apply).into()
                } else if self.draft_dirty {
                    widget::column::with_capacity(4)
                        .push(widget::text::body(fl!("invalid-configuration")))
                        .extend(validation.iter().map(|issue| {
                            Element::from(widget::text::caption(validation_issue_message(
                                snapshot, issue,
                            )))
                        }))
                        .into()
                } else {
                    button.into()
                }
            }
        };
        let mut content = widget::column::with_capacity(10)
            .spacing(16)
            .padding(24)
            .push(navigation)
            .push(arrangement_panel);
        if let Some(nudge) = nudge {
            content = content.push(nudge);
        }
        if let Some(id) = self.selected {
            content = content.push(self.output_controls(id));
        }
        let mut footer = widget::column::with_capacity(2)
            .spacing(8)
            .padding([12, 24]);
        if let Some(error) = &self.error {
            footer = footer.push(
                widget::row::with_capacity(2)
                    .spacing(12)
                    .align_y(Alignment::Center)
                    .push(widget::text::body(error.clone()))
                    .push(widget::button::text(fl!("close")).on_press(Message::DismissError)),
            );
        }
        footer = footer.push(status);
        widget::column::with_capacity(2)
            .push(widget::scrollable(content).height(Length::Fill))
            .push(widget::container(footer).width(Length::Fill))
            .height(Length::Fill)
            .into()
    }

    fn subscription(&self) -> Subscription<Message> {
        let timer =
            cosmic::iced::time::every(std::time::Duration::from_secs(1)).map(|_| Message::Tick);
        let outputs = listen_raw(|event, _, _| {
            if let cosmic::iced::Event::PlatformSpecific(PlatformSpecific::Wayland(
                WaylandEvent::Output(event, output),
            )) = event
            {
                Some(Message::WaylandOutput(event, output))
            } else {
                None
            }
        });
        Subscription::batch([timer, outputs])
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Ready(result) => match result {
                Ok(ready) => {
                    self.service = Some(ready.service);
                    self.notification_actions = ready.notification_actions;
                    self.replace_snapshot(ready.snapshot);
                }
                Err(error) => self.error = Some(error),
            },
            Message::Select(id) => {
                self.selected = Some(id);
                self.sync_mirror_tabs();
            }
            Message::MirrorTab(tab) => {
                if let Some(id) = self.mirror_tabs.data::<OutputId>(tab).copied() {
                    self.mirror_tabs.activate(tab);
                    self.selected = Some(id);
                }
            }
            Message::Toggle(id, value) => {
                if self.editing_allowed() {
                    if !value
                        && let Some(state) = self.draft.as_ref().and_then(|draft| {
                            disable_mirror_source_request(&draft.configuration, id)
                        })
                    {
                        self.disable_mirror_source_dialog = Some(state);
                        return Task::none();
                    }
                    if let Some(draft) = &mut self.draft
                        && let Some(output) = draft.configuration.outputs.get_mut(&id)
                    {
                        output.enabled = value;
                        self.draft_dirty = true;
                    }
                }
            }
            Message::Primary(id) => {
                if self.editing_allowed()
                    && let Some(draft) = &mut self.draft
                {
                    draft.configuration.xwayland_primary = Some(id);
                    self.draft_dirty = true;
                }
            }
            Message::Resolution(id, resolution) => {
                let next_mode = resolution.and_then(|resolution| {
                    self.observed
                        .as_ref()
                        .and_then(|snapshot| snapshot.outputs.get(&id))
                        .zip(
                            self.draft
                                .as_ref()
                                .and_then(|draft| draft.configuration.outputs.get(&id)),
                        )
                        .and_then(|(observed, configured)| {
                            mode_for_resolution(&observed.modes, configured.mode, resolution)
                        })
                });
                if self.editing_allowed()
                    && let Some(next_mode) = next_mode
                    && let Some(configured) = self
                        .draft
                        .as_mut()
                        .and_then(|draft| draft.configuration.outputs.get_mut(&id))
                    && configured.mode != Some(next_mode)
                {
                    configured.mode = Some(next_mode);
                    self.draft_dirty = true;
                }
            }
            Message::RefreshRate(id, refresh_millihz) => {
                let next_mode = refresh_millihz.and_then(|refresh_millihz| {
                    self.observed
                        .as_ref()
                        .and_then(|snapshot| snapshot.outputs.get(&id))
                        .zip(
                            self.draft
                                .as_ref()
                                .and_then(|draft| draft.configuration.outputs.get(&id)),
                        )
                        .and_then(|(observed, configured)| {
                            mode_for_refresh_rate(&observed.modes, configured.mode, refresh_millihz)
                        })
                });
                if self.editing_allowed()
                    && let Some(next_mode) = next_mode
                    && let Some(configured) = self
                        .draft
                        .as_mut()
                        .and_then(|draft| draft.configuration.outputs.get_mut(&id))
                    && configured.mode != Some(next_mode)
                {
                    configured.mode = Some(next_mode);
                    self.draft_dirty = true;
                }
            }
            Message::Scale(id, value) => {
                if self.editing_allowed()
                    && let (Some(draft), Ok(scale)) = (&mut self.draft, Scale::new(value))
                    && let Some(output) = draft.configuration.outputs.get_mut(&id)
                {
                    output.scale = scale;
                    self.draft_dirty = true;
                }
            }
            Message::Transform(id, transform) => {
                if self.editing_allowed()
                    && let Some(draft) = &mut self.draft
                    && let Some(output) = draft.configuration.outputs.get_mut(&id)
                {
                    output.transform = transform;
                    self.draft_dirty = true;
                }
            }
            Message::MoveSelected(id, direction) => {
                if self.editing_allowed()
                    && let Some(snapshot) = &self.observed
                    && let Some(draft) = &mut self.draft
                    && let Some(positions) =
                        move_selected_positions(snapshot, &draft.configuration, id, direction)
                    && apply_arrangement_positions(&mut draft.configuration, &positions)
                {
                    self.draft_dirty = true;
                }
            }
            Message::Arrange(positions) => {
                if self.editing_allowed()
                    && let Some(draft) = &mut self.draft
                    && apply_arrangement_positions(&mut draft.configuration, &positions)
                {
                    self.draft_dirty = true;
                }
            }
            Message::DisplayFilter(filter) => {
                self.display_filters.activate(filter);
                self.ensure_valid_selection();
            }
            Message::LayoutMode(mode) => {
                if self.editing_allowed()
                    && let Some(snapshot) = &self.observed
                    && let Some(draft) = &mut self.draft
                {
                    match self.layout_modes.data::<Preset>(mode).copied() {
                        Some(Preset::Mirror) => {
                            self.error = None;
                            self.mirror_dialog = Some(prepare_mirror_dialog(
                                snapshot,
                                &draft.configuration,
                                self.selected,
                            ));
                        }
                        Some(Preset::Extend) => {
                            if self.layout_modes.is_active(mode) {
                                return Task::none();
                            }
                            match select_layout_mode(
                                snapshot,
                                &mut draft.configuration,
                                &mut self.layout_modes,
                                mode,
                            ) {
                                Ok(changed) => self.draft_dirty |= changed,
                                Err(error) => self.error = Some(error.to_string()),
                            }
                        }
                        None => {}
                    }
                }
            }
            Message::ToggleMirrorOutput(id, selected) => {
                if self.editing_allowed()
                    && let Some(snapshot) = &self.observed
                    && let Some(draft) = &self.draft
                    && let Some(dialog) = &mut self.mirror_dialog
                {
                    if selected {
                        dialog.selected.insert(id);
                    } else {
                        dialog.selected.remove(&id);
                    }
                    update_mirror_plan(snapshot, &draft.configuration, dialog);
                }
            }
            Message::SelectMirrorSource(id) => {
                if self.editing_allowed()
                    && let Some(snapshot) = &self.observed
                    && let Some(draft) = &self.draft
                    && let Some(dialog) = &mut self.mirror_dialog
                    && dialog.selected.contains(&id)
                {
                    dialog.source = Some(id);
                    update_mirror_plan(snapshot, &draft.configuration, dialog);
                }
            }
            Message::AcceptMirror => {
                if self.editing_allowed()
                    && self
                        .mirror_dialog
                        .as_ref()
                        .is_some_and(|dialog| dialog.plan.is_ok())
                    && let Some(proposal) = self.mirror_dialog.take()
                    && let Some(snapshot) = &self.observed
                    && let Some(draft) = &mut self.draft
                {
                    match accept_mirror_proposal(
                        snapshot,
                        &mut draft.configuration,
                        &mut self.layout_modes,
                        proposal,
                    ) {
                        Ok(changed) => {
                            self.error = None;
                            self.draft_dirty |= changed;
                        }
                        Err(MirrorProposalError::Stale) => {
                            self.error = Some(fl!("outputs-changed"));
                        }
                    }
                }
            }
            Message::CancelMirror => {
                self.mirror_dialog = None;
            }
            Message::ConfirmDisableMirrorSource => {
                if self.editing_allowed()
                    && let Some(state) = self.disable_mirror_source_dialog.take()
                    && let Some(draft) = &mut self.draft
                {
                    self.draft_dirty |= disable_mirror_group(&mut draft.configuration, &state);
                }
            }
            Message::CancelDisableMirrorSource => {
                self.disable_mirror_source_dialog = None;
            }
            Message::Apply => {
                let validation = self
                    .observed
                    .as_ref()
                    .zip(self.draft.as_ref())
                    .map(|(snapshot, draft)| validate(snapshot, &draft.configuration))
                    .unwrap_or_default();
                if !apply_is_available(&self.transaction, self.draft_dirty, &validation) {
                    return Task::none();
                }
                let dismiss_identification = self.dismiss_identification();
                let (Some(service), Some(draft), Some(base_snapshot)) =
                    (&self.service, &self.draft, &self.observed)
                else {
                    return dismiss_identification;
                };
                let service = Arc::clone(service);
                let draft = draft.clone();
                let base_snapshot = base_snapshot.clone();
                self.error = None;
                self.transaction = TransactionState::Testing {
                    id: TransactionId(0),
                };
                let apply = cosmic::iced::Task::perform(
                    async move {
                        let mut service = service.lock().await;
                        service.reset_failed_transaction();
                        let result = service.apply_draft_from(draft, base_snapshot).await;
                        let snapshot = service_snapshot(&service);
                        match result {
                            Ok(_) => Ok(snapshot),
                            Err(error) => Err((snapshot, apply_error_message(&error))),
                        }
                    },
                    Message::Applied,
                )
                .map(cosmic::Action::App);
                return Task::batch([dismiss_identification, apply]);
            }
            Message::Applied(result) => match result {
                Ok(snapshot) => self.replace_snapshot(snapshot),
                Err((snapshot, error)) => {
                    self.replace_snapshot(snapshot);
                    self.error = Some(error);
                }
            },
            Message::Keep => {
                return service_task(
                    self.service.as_ref(),
                    ServiceOperation::Confirm,
                    Message::Kept,
                );
            }
            Message::Kept(result) | Message::Reverted(result) => {
                let dismiss_identification = self.dismiss_identification();
                match result {
                    Ok(snapshot) => self.replace_snapshot(snapshot),
                    Err(error) => {
                        self.transaction = TransactionState::Failed(error.clone());
                        self.error = Some(error);
                    }
                }
                return dismiss_identification;
            }
            Message::Refreshed(result) => match result {
                Ok(snapshot) => {
                    let generation_changed = self.observed.as_ref().is_some_and(|observed| {
                        observed.generation != snapshot.observed.generation
                    });
                    self.refresh_snapshot(snapshot);
                    if generation_changed && !self.identification_surfaces.is_empty() {
                        return self.dismiss_identification();
                    }
                }
                Err(error) => {
                    self.transaction = TransactionState::Failed(error.clone());
                    self.error = Some(error);
                }
            },
            Message::Revert => {
                let dismiss_identification = self.dismiss_identification();
                let revert = service_task(
                    self.service.as_ref(),
                    ServiceOperation::Revert,
                    Message::Reverted,
                );
                return Task::batch([dismiss_identification, revert]);
            }
            Message::Tick => {
                let notification_action = self.notification_actions.as_ref().and_then(|actions| {
                    actions
                        .try_lock()
                        .ok()
                        .and_then(|mut receiver| receiver.try_recv().ok())
                });
                match notification_action {
                    Some(NotificationAction::Keep(transaction)) => {
                        return service_task(
                            self.service.as_ref(),
                            ServiceOperation::ConfirmNotification(transaction),
                            Message::Kept,
                        );
                    }
                    Some(NotificationAction::Revert(transaction)) => {
                        return service_task(
                            self.service.as_ref(),
                            ServiceOperation::RevertNotification(transaction),
                            Message::Reverted,
                        );
                    }
                    Some(NotificationAction::UndoProfile) => {
                        return profile_service_task(
                            self.service.as_ref(),
                            ProfileOperation::UndoAutomatic,
                            Message::ProfileOperationFinished,
                        );
                    }
                    Some(NotificationAction::OpenProfiles) => self.show_page(AppPage::Profiles),
                    None => {}
                }
                let expired = identification_has_expired(
                    self.identification_deadline,
                    std::time::Instant::now(),
                );
                let dismiss_identification = if expired {
                    self.dismiss_identification()
                } else {
                    Task::none()
                };
                let tick = service_task(
                    self.service.as_ref(),
                    ServiceOperation::RefreshAndTick,
                    Message::Refreshed,
                );
                return Task::batch([dismiss_identification, tick]);
            }
            Message::Identify => {
                return self.identify_displays();
            }
            Message::IdentificationExpired(generation) => {
                if generation == self.identification_generation {
                    return self.dismiss_identification();
                }
            }
            Message::WaylandOutput(event, output) => {
                if let Some(connector) = self.wayland_outputs.handle(event, output) {
                    let mut retained = Vec::new();
                    let mut tasks = Vec::new();
                    for (id, surface_connector) in self.identification_surfaces.drain(..) {
                        if surface_connector == connector {
                            tasks.push(hide_surface(id));
                        } else {
                            retained.push((id, surface_connector));
                        }
                    }
                    self.identification_surfaces = retained;
                    return Task::batch(tasks);
                }
            }
            Message::PageTab(tab) => {
                if self.page_tabs.data::<AppPage>(tab).is_some() {
                    self.page_tabs.activate(tab);
                }
            }
            Message::ProfileNameChanged(name) => self.profile_name = name,
            Message::RememberProfile => {
                let name = self.profile_name.clone();
                self.profile_name.clear();
                return profile_service_task(
                    self.service.as_ref(),
                    ProfileOperation::Remember(name),
                    Message::ProfileOperationFinished,
                );
            }
            Message::UseProfile(id) => {
                self.show_page(AppPage::Displays);
                return profile_service_task(
                    self.service.as_ref(),
                    ProfileOperation::Prepare(id),
                    Message::ProfileOperationFinished,
                );
            }
            Message::RenameProfile(id) => {
                let name = self.profile_name.clone();
                return profile_service_task(
                    self.service.as_ref(),
                    ProfileOperation::Rename(id, name),
                    Message::ProfileOperationFinished,
                );
            }
            Message::DuplicateProfile(id) => {
                let name = self
                    .profiles
                    .iter()
                    .find(|profile| profile.profile.id == id)
                    .map_or_else(
                        || fl!("profile-copy"),
                        |profile| format!("{} ({})", profile.profile.name, fl!("profile-copy")),
                    );
                return profile_service_task(
                    self.service.as_ref(),
                    ProfileOperation::Duplicate(id, name),
                    Message::ProfileOperationFinished,
                );
            }
            Message::DeleteProfile(id) => {
                return profile_service_task(
                    self.service.as_ref(),
                    ProfileOperation::Delete(id),
                    Message::ProfileOperationFinished,
                );
            }
            Message::SetProfileAction(id, action) => {
                return profile_service_task(
                    self.service.as_ref(),
                    ProfileOperation::SetAction(id, action),
                    Message::ProfileOperationFinished,
                );
            }
            Message::ToggleProfileTrigger(id, trigger, enabled) => {
                return profile_service_task(
                    self.service.as_ref(),
                    ProfileOperation::SetTrigger(id, trigger, enabled),
                    Message::ProfileOperationFinished,
                );
            }
            Message::RestoreHistory(index) => {
                self.show_page(AppPage::Displays);
                return profile_service_task(
                    self.service.as_ref(),
                    ProfileOperation::RestoreHistory(index),
                    Message::ProfileOperationFinished,
                );
            }
            Message::ImportProfile => {
                let Some(service) = self.service.clone() else {
                    return Task::none();
                };
                return cosmic::iced::Task::perform(
                    async move {
                        let Some(bytes) = choose_profile_to_import()
                            .await
                            .map_err(|error| error.to_string())?
                        else {
                            let service = service.lock().await;
                            return Ok(service_snapshot(&service));
                        };
                        let mut service = service.lock().await;
                        service
                            .import_profile(&bytes)
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(service_snapshot(&service))
                    },
                    Message::ProfileOperationFinished,
                )
                .map(cosmic::Action::App);
            }
            Message::ExportProfile(id, name) => {
                let Some(service) = self.service.clone() else {
                    return Task::none();
                };
                return cosmic::iced::Task::perform(
                    async move {
                        let service = service.lock().await;
                        let bytes = service
                            .export_profile(id)
                            .map_err(|error| error.to_string())?;
                        let snapshot = service_snapshot(&service);
                        drop(service);
                        let suggested = format!("{}.json", safe_file_name(&name));
                        choose_profile_export_destination(&suggested, &bytes)
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(snapshot)
                    },
                    Message::ProfileOperationFinished,
                )
                .map(cosmic::Action::App);
            }
            Message::SetTopologyDebounce(milliseconds) => {
                return profile_service_task(
                    self.service.as_ref(),
                    ProfileOperation::SetDebounce(milliseconds),
                    Message::ProfileOperationFinished,
                );
            }
            Message::ProfileOperationFinished(result) => match result {
                Ok(snapshot) => self.replace_snapshot(snapshot),
                Err(error) => self.error = Some(error),
            },
            Message::DismissError => {
                let failed = matches!(self.transaction, TransactionState::Failed(_));
                dismiss_error_state(&mut self.error, &mut self.transaction);
                if failed {
                    return service_task(
                        self.service.as_ref(),
                        ServiceOperation::DismissFailure,
                        Message::Refreshed,
                    );
                }
            }
        }
        self.sync_layout_mode();
        self.sync_mirror_tabs();
        self.refresh_draft_dirty();
        Task::none()
    }
}

fn disable_layer_surface_corner_hints(core: &mut cosmic::Core) {
    // libcosmic applies Auto::System radii before a new layer surface has
    // received its configure size. COSMIC then rejects the hint as
    // radius_too_large. Identification cards paint their own rounded shape, so
    // they do not need this compositor hint.
    let mut automatic = core.auto_corner_radius();
    automatic.remove(cosmic::core::Auto::System);
    core.set_auto_corner_radius(automatic);
}

fn transaction_is_recoverable(transaction: &TransactionState) -> bool {
    matches!(
        transaction,
        TransactionState::Idle | TransactionState::Failed(_)
    )
}

fn draft_has_changes(
    observed: Option<&ObservedSnapshot>,
    draft: Option<&ConfigurationDraft>,
) -> bool {
    observed.zip(draft).is_some_and(|(observed, draft)| {
        !configuration_matches_snapshot(&draft.configuration, observed)
    })
}

fn apply_is_available(
    transaction: &TransactionState,
    draft_dirty: bool,
    validation: &[ValidationIssue],
) -> bool {
    transaction_is_recoverable(transaction) && draft_dirty && validation.is_empty()
}

fn dismiss_error_state(error: &mut Option<String>, transaction: &mut TransactionState) {
    *error = None;
    if matches!(transaction, TransactionState::Failed(_)) {
        *transaction = TransactionState::Idle;
    }
}

fn apply_error_message(error: &ServiceError) -> String {
    match error {
        ServiceError::OutputsChanged => fl!("outputs-changed"),
        ServiceError::OutputStateChanging
        | ServiceError::Backend(crate::backend::BackendError::StaleGeneration) => {
            fl!("output-state-changing")
        }
        _ => error.to_string(),
    }
}

fn service_snapshot(service: &DisplayService) -> ServiceSnapshot {
    ServiceSnapshot {
        observed: service.observed.clone(),
        draft: service.draft.clone(),
        transaction: service.transaction.clone(),
        confirmation_seconds_remaining: service.confirmation_seconds_remaining(),
        profiles: service
            .profiles()
            .iter()
            .cloned()
            .filter_map(|profile| {
                service
                    .match_profile(profile.id)
                    .ok()
                    .map(|matched| ProfileViewModel { profile, matched })
            })
            .collect(),
        history_count: service.history().len(),
        topology_debounce_ms: service.topology_debounce_ms(),
    }
}

fn profile_match_label(matched: &ProfileMatch) -> String {
    let confidence = match matched.confidence {
        MatchConfidence::Exact => fl!("profile-match-exact"),
        MatchConfidence::Adaptable => fl!("profile-match-adaptable"),
        MatchConfidence::Ambiguous => fl!("profile-match-ambiguous"),
        MatchConfidence::Insufficient => fl!("profile-match-insufficient"),
    };
    format!(
        "{confidence} · {} {}",
        matched.score,
        fl!("profile-match-points")
    )
}

fn profile_adaptation_label(adaptation: &ProfileAdaptation) -> String {
    match adaptation {
        ProfileAdaptation::MissingOutput(_) => fl!("profile-change-output-missing"),
        ProfileAdaptation::ExtraOutput(_) => fl!("profile-change-output-extra"),
        ProfileAdaptation::ModeChanged { .. } => fl!("profile-change-mode"),
        ProfileAdaptation::MirrorRemoved(_) => fl!("profile-change-mirror"),
        ProfileAdaptation::PrimaryChanged => fl!("profile-change-primary"),
    }
}

fn profile_evidence_label(evidence: &str) -> String {
    match evidence {
        "edid" => fl!("profile-evidence-edid"),
        "make-model-serial" => fl!("profile-evidence-make-model-serial"),
        "make-model" => fl!("profile-evidence-make-model"),
        "connector" => fl!("profile-evidence-connector"),
        "drm-path" => fl!("profile-evidence-drm"),
        "dock" => fl!("profile-evidence-dock"),
        "physical-size" => fl!("profile-evidence-size"),
        "kind" => fl!("profile-evidence-kind"),
        other => other.to_owned(),
    }
}

fn automation_button(
    id: ProfileId,
    current: AutomationAction,
    target: AutomationAction,
    label: String,
) -> Element<'static, Message> {
    if current == target {
        widget::button::suggested(label).into()
    } else {
        widget::button::text(label)
            .on_press(Message::SetProfileAction(id, target))
            .into()
    }
}

fn safe_file_name(name: &str) -> String {
    let value = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '-'
            }
        })
        .collect::<String>();
    value.trim_matches('-').to_owned()
}

#[derive(Clone, Copy)]
enum ServiceOperation {
    Confirm,
    Revert,
    ConfirmNotification(TransactionId),
    RevertNotification(TransactionId),
    RefreshAndTick,
    DismissFailure,
}

enum ProfileOperation {
    Remember(String),
    Prepare(ProfileId),
    Rename(ProfileId, String),
    Duplicate(ProfileId, String),
    Delete(ProfileId),
    SetAction(ProfileId, AutomationAction),
    SetTrigger(ProfileId, AutomationTrigger, bool),
    RestoreHistory(usize),
    UndoAutomatic,
    SetDebounce(u64),
}

fn profile_service_task(
    service: Option<&SharedService>,
    operation: ProfileOperation,
    message: fn(Result<ServiceSnapshot, String>) -> Message,
) -> Task<Message> {
    let Some(service) = service.cloned() else {
        return Task::none();
    };
    cosmic::iced::Task::perform(
        async move {
            let mut service = service.lock().await;
            let result: Result<(), ServiceError> = match operation {
                ProfileOperation::Remember(name) => service
                    .remember_current_configuration(name)
                    .await
                    .map(|_| ()),
                ProfileOperation::Prepare(id) => service.prepare_profile(id).map(|_| ()),
                ProfileOperation::Rename(id, name) => service.rename_profile(id, name).await,
                ProfileOperation::Duplicate(id, name) => {
                    service.duplicate_profile(id, name).await.map(|_| ())
                }
                ProfileOperation::Delete(id) => service.delete_profile(id).await,
                ProfileOperation::SetAction(id, action) => {
                    service.set_profile_action(id, action).await
                }
                ProfileOperation::SetTrigger(id, trigger, enabled) => {
                    service.set_profile_trigger(id, trigger, enabled).await
                }
                ProfileOperation::RestoreHistory(index) => {
                    service.restore_history(index, false).await.map(|_| ())
                }
                ProfileOperation::UndoAutomatic => {
                    service.undo_automatic_profile().await.map(|_| ())
                }
                ProfileOperation::SetDebounce(milliseconds) => {
                    service.set_topology_debounce_ms(milliseconds).await
                }
            };
            result.map_err(|error| error.to_string())?;
            Ok(service_snapshot(&service))
        },
        message,
    )
    .map(cosmic::Action::App)
}

fn service_task(
    service: Option<&SharedService>,
    operation: ServiceOperation,
    message: fn(Result<ServiceSnapshot, String>) -> Message,
) -> Task<Message> {
    let Some(service) = service.cloned() else {
        return Task::none();
    };
    cosmic::iced::Task::perform(
        async move {
            let mut service = service.lock().await;
            let result: Result<(), crate::service::ServiceError> = match operation {
                ServiceOperation::Confirm => service.confirm().await,
                ServiceOperation::Revert => {
                    tracing::debug!("display rollback requested from settings UI");
                    service.revert().await
                }
                ServiceOperation::ConfirmNotification(transaction) => service
                    .confirm_from_notification(transaction)
                    .await
                    .map(|_| ()),
                ServiceOperation::RevertNotification(transaction) => service
                    .revert_from_notification(transaction)
                    .await
                    .map(|_| ()),
                ServiceOperation::RefreshAndTick => match service.refresh().await {
                    Ok(()) => service.tick().await,
                    Err(error) => Err(error),
                },
                ServiceOperation::DismissFailure => service.dismiss_failure().await,
            };
            result.map_err(|error| error.to_string())?;
            Ok(service_snapshot(&service))
        },
        message,
    )
    .map(cosmic::Action::App)
}

fn apply_arrangement_positions(
    configuration: &mut DisplayConfiguration,
    positions: &[(OutputId, Point)],
) -> bool {
    if positions.is_empty()
        || !positions
            .iter()
            .all(|(id, _)| configuration.outputs.contains_key(id))
    {
        return false;
    }
    for (id, position) in positions {
        if let Some(output) = configuration.outputs.get_mut(id) {
            output.position = *position;
        }
    }
    true
}

fn validation_issue_message(snapshot: &ObservedSnapshot, issue: &ValidationIssue) -> String {
    match issue {
        ValidationIssue::Overlap(left, right) => fl!(
            "outputs-overlap",
            left = validation_output_name(snapshot, *left),
            right = validation_output_name(snapshot, *right)
        ),
        _ => issue.to_string(),
    }
}

fn validation_output_name(snapshot: &ObservedSnapshot, id: OutputId) -> String {
    let fallback_number = || {
        display_number(snapshot, id).unwrap_or_else(|| usize::try_from(id.0).unwrap_or(usize::MAX))
    };
    let Some(output) = snapshot.outputs.get(&id) else {
        return fl!("display-number", number = fallback_number());
    };
    if output.kind == crate::domain::OutputKind::Internal {
        return fl!("laptop-display");
    }
    crate::i18n::manufacturer_model_name(output)
        .unwrap_or_else(|| fl!("display-number", number = fallback_number()))
}

pub fn parse_backend_mode(args: impl IntoIterator<Item = String>) -> Result<BackendMode, String> {
    for argument in args {
        if let Some(value) = argument.strip_prefix("--simulate=") {
            let outputs = value
                .parse::<usize>()
                .map_err(|_| "--simulate expects 1, 2, 3, or 4".to_string())?;
            if (1..=4).contains(&outputs) {
                return Ok(BackendMode::Simulated(outputs));
            }
            return Err("--simulate expects 1, 2, 3, or 4".into());
        }
    }
    Ok(BackendMode::Wayland)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ModeId, SnapshotGeneration};
    use crate::test_support::snapshot;

    fn mirror_all(snapshot: &ObservedSnapshot) -> DisplayConfiguration {
        let configuration = DisplayConfiguration::from_snapshot(snapshot);
        plan_mirror(
            snapshot,
            &configuration,
            &MirrorRequest {
                output_ids: snapshot.outputs.keys().copied().collect(),
                preferred_source: snapshot.outputs.keys().next().copied(),
            },
        )
        .unwrap()
        .configuration
    }

    fn visible_text(text: &str) -> String {
        text.chars()
            .filter(|character| !matches!(character, '\u{2068}' | '\u{2069}'))
            .collect()
    }

    fn display_mode(
        id: u64,
        width: u32,
        height: u32,
        refresh_millihz: u32,
        preferred: bool,
    ) -> DisplayMode {
        DisplayMode {
            id: ModeId(id),
            size: PixelSize { width, height },
            refresh_millihz,
            preferred,
        }
    }

    #[test]
    fn display_filters_start_active_and_toggle_independently() {
        let mut filters = display_filter_model();
        assert_eq!(
            output_visibility(&filters),
            crate::arrangement::OutputVisibility::ALL
        );

        assert!(filters.activate_position(0));
        assert_eq!(
            output_visibility(&filters),
            crate::arrangement::OutputVisibility {
                internal: false,
                external: true,
            }
        );

        assert!(filters.activate_position(1));
        assert_eq!(
            output_visibility(&filters),
            crate::arrangement::OutputVisibility {
                internal: false,
                external: false,
            }
        );
    }

    #[test]
    fn page_tabs_start_on_displays_and_support_programmatic_navigation() {
        let (mut app, _) = <DisplayApp as cosmic::Application>::init(
            cosmic::Core::default(),
            Flags {
                backend: BackendMode::Simulated(2),
            },
        );

        assert_eq!(app.current_page(), AppPage::Displays);
        assert_eq!(
            app.page_tabs.active_data::<AppPage>(),
            Some(&AppPage::Displays)
        );
        let displays = page_tab_entity(&app.page_tabs, AppPage::Displays).unwrap();
        assert!(app.page_tabs.icon(displays).is_some());

        let profiles = page_tab_entity(&app.page_tabs, AppPage::Profiles).unwrap();
        assert!(app.page_tabs.icon(profiles).is_some());
        let _ = <DisplayApp as cosmic::Application>::update(&mut app, Message::PageTab(profiles));
        assert_eq!(app.current_page(), AppPage::Profiles);
        assert_eq!(
            app.page_tabs.active_data::<AppPage>(),
            Some(&AppPage::Profiles)
        );

        app.show_page(AppPage::Displays);
        assert_eq!(app.current_page(), AppPage::Displays);
    }

    #[test]
    fn official_cosmic_icons_match_output_kinds_and_move_directions() {
        assert_eq!(output_tab_icon(OutputKind::Internal), INTERNAL_DISPLAY_ICON);
        assert_eq!(output_tab_icon(OutputKind::External), DISPLAY_ICON);
        assert_eq!(output_tab_icon(OutputKind::Unknown), DISPLAY_ICON);
        assert_eq!(
            move_direction_icon(MoveDirection::Left),
            "go-previous-symbolic"
        );
        assert_eq!(
            move_direction_icon(MoveDirection::Right),
            "go-next-symbolic"
        );
        assert_eq!(move_direction_icon(MoveDirection::Up), "go-up-symbolic");
        assert_eq!(move_direction_icon(MoveDirection::Down), "go-down-symbolic");
        assert_eq!(
            visible_text(&move_direction_label(MoveDirection::Left)),
            "Move left"
        );
        assert_eq!(orientation_radians(Transform::Normal), 0.0);
        assert_eq!(
            orientation_radians(Transform::Rotate90),
            -std::f32::consts::FRAC_PI_2
        );
        assert_eq!(
            orientation_radians(Transform::Rotate180),
            -std::f32::consts::PI
        );
        assert_eq!(
            orientation_radians(Transform::Rotate270),
            -3.0 * std::f32::consts::FRAC_PI_2
        );
    }

    #[test]
    fn mode_dropdown_choices_are_unique_and_keep_backend_order() {
        let modes = vec![
            display_mode(1, 1_920, 1_080, 60_000, false),
            display_mode(2, 1_920, 1_080, 60_000, true),
            display_mode(3, 1_920, 1_080, 75_000, false),
            display_mode(4, 2_560, 1_440, 60_000, true),
        ];

        assert_eq!(
            resolution_choices(&modes),
            vec![
                PixelSize {
                    width: 1_920,
                    height: 1_080,
                },
                PixelSize {
                    width: 2_560,
                    height: 1_440,
                },
            ]
        );
        assert_eq!(
            refresh_rate_choices(
                &modes,
                PixelSize {
                    width: 1_920,
                    height: 1_080,
                },
            ),
            vec![60_000, 75_000]
        );
    }

    #[test]
    fn resolution_selection_preserves_refresh_then_prefers_then_uses_highest() {
        let target = PixelSize {
            width: 2_560,
            height: 1_440,
        };
        let preserving = vec![
            display_mode(1, 1_920, 1_080, 60_000, true),
            display_mode(2, 2_560, 1_440, 60_000, false),
            display_mode(3, 2_560, 1_440, 144_000, true),
        ];
        assert_eq!(
            mode_for_resolution(&preserving, Some(ModeId(1)), target),
            Some(ModeId(2))
        );

        let preferred = vec![
            display_mode(1, 1_920, 1_080, 75_000, true),
            display_mode(2, 2_560, 1_440, 60_000, true),
            display_mode(3, 2_560, 1_440, 144_000, false),
        ];
        assert_eq!(
            mode_for_resolution(&preferred, Some(ModeId(1)), target),
            Some(ModeId(2))
        );

        let highest = vec![
            display_mode(1, 1_920, 1_080, 75_000, true),
            display_mode(2, 2_560, 1_440, 60_000, false),
            display_mode(3, 2_560, 1_440, 144_000, false),
        ];
        assert_eq!(
            mode_for_resolution(&highest, Some(ModeId(1)), target),
            Some(ModeId(3))
        );
    }

    #[test]
    fn refresh_selection_stays_within_the_configured_resolution() {
        let modes = vec![
            display_mode(1, 1_920, 1_080, 60_000, true),
            display_mode(2, 1_920, 1_080, 144_000, false),
            display_mode(3, 2_560, 1_440, 144_000, true),
        ];

        assert_eq!(
            mode_for_refresh_rate(&modes, Some(ModeId(1)), 144_000),
            Some(ModeId(2))
        );
        assert_eq!(mode_for_refresh_rate(&modes, Some(ModeId(1)), 75_000), None);
        assert_eq!(mode_for_refresh_rate(&modes, None, 144_000), None);
    }

    #[test]
    fn invalid_mode_dropdown_messages_do_not_dirty_the_draft() {
        let snapshot = snapshot(1);
        let initial_mode = snapshot.outputs[&OutputId(1)].current_mode;
        let (mut app, _) = <DisplayApp as cosmic::Application>::init(
            cosmic::Core::default(),
            Flags {
                backend: BackendMode::Simulated(1),
            },
        );
        app.observed = Some(snapshot.clone());
        app.draft = Some(ConfigurationDraft::from_snapshot(&snapshot));

        let _ = <DisplayApp as cosmic::Application>::update(
            &mut app,
            Message::Resolution(OutputId(1), None),
        );
        let _ = <DisplayApp as cosmic::Application>::update(
            &mut app,
            Message::RefreshRate(OutputId(1), Some(75_000)),
        );

        assert!(!app.draft_dirty);
        assert_eq!(
            app.draft.as_ref().unwrap().configuration.outputs[&OutputId(1)].mode,
            initial_mode
        );
    }

    #[test]
    fn mode_dropdown_messages_update_the_draft_with_compatible_modes() {
        let mut snapshot = snapshot(1);
        snapshot.outputs.get_mut(&OutputId(1)).unwrap().modes = vec![
            display_mode(1, 1_920, 1_080, 60_000, true),
            display_mode(2, 2_560, 1_440, 60_000, true),
            display_mode(3, 2_560, 1_440, 144_000, false),
        ];
        snapshot.outputs.get_mut(&OutputId(1)).unwrap().current_mode = Some(ModeId(1));
        let (mut app, _) = <DisplayApp as cosmic::Application>::init(
            cosmic::Core::default(),
            Flags {
                backend: BackendMode::Simulated(1),
            },
        );
        app.observed = Some(snapshot.clone());
        app.draft = Some(ConfigurationDraft::from_snapshot(&snapshot));

        let _ = <DisplayApp as cosmic::Application>::update(
            &mut app,
            Message::Resolution(
                OutputId(1),
                Some(PixelSize {
                    width: 2_560,
                    height: 1_440,
                }),
            ),
        );
        assert_eq!(
            app.draft.as_ref().unwrap().configuration.outputs[&OutputId(1)].mode,
            Some(ModeId(2))
        );
        assert!(app.draft_dirty);

        app.draft_dirty = false;
        let _ = <DisplayApp as cosmic::Application>::update(
            &mut app,
            Message::RefreshRate(OutputId(1), Some(144_000)),
        );
        assert_eq!(
            app.draft.as_ref().unwrap().configuration.outputs[&OutputId(1)].mode,
            Some(ModeId(3))
        );
        assert!(app.draft_dirty);
    }

    #[test]
    fn layout_mode_classification_retains_configured_disabled_mirroring() {
        let observed = snapshot(3);
        let extended = DisplayConfiguration::from_snapshot(&observed);
        assert_eq!(configuration_layout_mode(&extended), Preset::Extend);

        let mut mirrored = mirror_all(&observed);
        assert_eq!(configuration_layout_mode(&mirrored), Preset::Mirror);

        mirrored.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        mirrored.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;
        assert_eq!(configuration_layout_mode(&mirrored), Preset::Mirror);
        assert_eq!(
            configuration_layout_mode(&DisplayConfiguration::from_snapshot(&snapshot(1))),
            Preset::Extend
        );
    }

    #[test]
    fn mirror_tabs_include_every_configured_member_with_the_source_first() {
        let snapshot = snapshot(3);
        let mut configuration = mirror_all(&snapshot);
        configuration.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        let group = configured_mirror_group(&configuration, OutputId(2)).unwrap();

        let tabs = mirror_tab_model(&snapshot, &group, OutputId(2));
        let ids = tabs
            .iter()
            .filter_map(|tab| tabs.data::<OutputId>(tab).copied())
            .collect::<Vec<_>>();

        assert_eq!(ids, vec![OutputId(1), OutputId(2), OutputId(3)]);
        assert!(tabs.iter().all(|tab| tabs.icon(tab).is_some()));
        assert_eq!(
            tabs.data::<OutputId>(tabs.active()).copied(),
            Some(OutputId(2))
        );
    }

    #[test]
    fn mirror_targets_offer_only_target_controls() {
        let snapshot = snapshot(3);
        let configuration = mirror_all(&snapshot);

        assert_eq!(
            mirror_control_role(&configuration, OutputId(1)),
            MirrorControlRole::Source
        );
        assert_eq!(
            mirror_control_role(&configuration, OutputId(2)),
            MirrorControlRole::Target
        );
        assert_eq!(
            mirror_control_role(&DisplayConfiguration::from_snapshot(&snapshot), OutputId(2)),
            MirrorControlRole::Standalone
        );
        assert_eq!(movable_selection(&configuration, Some(OutputId(2))), None);
    }

    #[test]
    fn disabling_a_mirror_source_requires_confirmation_and_disables_its_targets() {
        let snapshot = snapshot(3);
        let mut configuration = mirror_all(&snapshot);
        configuration.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;

        let request = disable_mirror_source_request(&configuration, OutputId(1)).unwrap();
        assert_eq!(
            request,
            DisableMirrorSourceDialogState {
                source: OutputId(1),
                targets: vec![OutputId(2)],
            }
        );
        assert!(disable_mirror_group(&mut configuration, &request));
        assert!(!configuration.outputs[&OutputId(1)].enabled);
        assert!(!configuration.outputs[&OutputId(2)].enabled);
        assert_eq!(
            configuration.outputs[&OutputId(2)].mirror_of,
            Some(OutputId(1))
        );
        assert_eq!(
            configuration.outputs[&OutputId(3)].mirror_of,
            Some(OutputId(1))
        );
        assert!(disable_mirror_source_request(&configuration, OutputId(1)).is_none());
    }

    #[test]
    fn selecting_extend_only_clears_mirror_relationships() {
        let snapshot = snapshot(3);
        let mut configuration = mirror_all(&snapshot);
        let positions = configuration
            .outputs
            .iter()
            .map(|(&id, output)| (id, output.position))
            .collect::<Vec<_>>();
        let mut modes = layout_mode_model();
        sync_layout_mode(&mut modes, &configuration);
        let extend = layout_mode_entity(&modes, Preset::Extend).unwrap();

        assert!(select_layout_mode(&snapshot, &mut configuration, &mut modes, extend).unwrap());
        assert_eq!(configuration_layout_mode(&configuration), Preset::Extend);
        assert_eq!(
            configuration
                .outputs
                .iter()
                .map(|(&id, output)| (id, output.position))
                .collect::<Vec<_>>(),
            positions
        );
    }

    #[test]
    fn mirror_dialog_defaults_to_only_the_selected_output() {
        let snapshot = snapshot(3);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let dialog = prepare_mirror_dialog(&snapshot, &configuration, Some(OutputId(2)));

        assert_eq!(dialog.selected, BTreeSet::from([OutputId(2)]));
        assert_eq!(dialog.source, Some(OutputId(2)));
        assert_eq!(dialog.plan, Err(MirrorError::TooFewOutputs));
    }

    #[test]
    fn mirror_dialog_restores_the_active_group_from_source_or_target_selection() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mirror_of = Some(OutputId(1));

        for selected_output in [OutputId(1), OutputId(2)] {
            let dialog = prepare_mirror_dialog(&snapshot, &configuration, Some(selected_output));

            assert_eq!(dialog.selected, BTreeSet::from([OutputId(1), OutputId(2)]));
            assert_eq!(dialog.source, Some(OutputId(1)));
            assert!(dialog.plan.is_ok());
        }
    }

    #[test]
    fn accepting_the_unchanged_active_group_does_not_dirty_the_draft() {
        let mut snapshot = snapshot(3);
        let target = snapshot.outputs.get_mut(&OutputId(2)).unwrap();
        target.current_mode = None;
        target.mirroring = Some(OutputId(1));
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let (mut app, _) = <DisplayApp as cosmic::Application>::init(
            cosmic::Core::default(),
            Flags {
                backend: BackendMode::Simulated(3),
            },
        );
        app.observed = Some(snapshot.clone());
        let mut draft = ConfigurationDraft::from_snapshot(&snapshot);
        draft.configuration = configuration.clone();
        app.draft = Some(draft);
        app.selected = Some(OutputId(1));
        app.sync_layout_mode();
        let mirror = layout_mode_entity(&app.layout_modes, Preset::Mirror).unwrap();

        let _ = <DisplayApp as cosmic::Application>::update(&mut app, Message::LayoutMode(mirror));
        assert!(
            app.mirror_dialog
                .as_ref()
                .is_some_and(|dialog| dialog.plan.is_ok())
        );
        let _ = <DisplayApp as cosmic::Application>::update(&mut app, Message::AcceptMirror);

        assert!(app.mirror_dialog.is_none());
        assert!(!app.draft_dirty);
        assert_eq!(app.draft.as_ref().unwrap().configuration, configuration);
    }

    #[test]
    fn mirror_dialog_can_add_an_output_when_an_existing_target_has_no_mode() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let existing_target = configuration.outputs.get_mut(&OutputId(2)).unwrap();
        existing_target.mode = None;
        existing_target.mirror_of = Some(OutputId(1));
        let mut dialog = prepare_mirror_dialog(&snapshot, &configuration, Some(OutputId(1)));

        dialog.selected.insert(OutputId(3));
        update_mirror_plan(&snapshot, &configuration, &mut dialog);

        assert!(dialog.plan.is_ok());
    }

    #[test]
    fn mirror_dialog_uses_the_only_active_group_for_an_unrelated_selection() {
        let snapshot = snapshot(3);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mirror_of = Some(OutputId(1));

        let dialog = prepare_mirror_dialog(&snapshot, &configuration, Some(OutputId(3)));

        assert_eq!(dialog.selected, BTreeSet::from([OutputId(1), OutputId(2)]));
        assert_eq!(dialog.source, Some(OutputId(1)));
    }

    #[test]
    fn unrelated_selection_does_not_choose_between_multiple_active_groups() {
        let groups = vec![
            MirrorGroup {
                source_output: OutputId(1),
                output_ids: BTreeSet::from([OutputId(1), OutputId(2)]),
            },
            MirrorGroup {
                source_output: OutputId(3),
                output_ids: BTreeSet::from([OutputId(3), OutputId(4)]),
            },
        ];

        assert_eq!(
            preferred_active_mirror_group(&groups, Some(OutputId(5))),
            None
        );
    }

    #[test]
    fn invalid_mirror_message_reports_the_specific_validation_issue() {
        let snapshot = snapshot(2);
        let message = mirror_error_message(
            &snapshot,
            &MirrorError::InvalidConfiguration(vec![ValidationIssue::Overlap(
                OutputId(1),
                OutputId(2),
            )]),
        );

        assert!(message.contains("Laptop display"));
        assert!(message.contains(&validation_output_name(&snapshot, OutputId(2))));
    }

    #[test]
    fn mirror_selector_requires_a_second_output_and_cancel_preserves_the_draft() {
        let snapshot = snapshot(3);
        let original = DisplayConfiguration::from_snapshot(&snapshot);
        let (mut app, _) = <DisplayApp as cosmic::Application>::init(
            cosmic::Core::default(),
            Flags {
                backend: BackendMode::Simulated(3),
            },
        );
        app.observed = Some(snapshot.clone());
        app.draft = Some(ConfigurationDraft::from_snapshot(&snapshot));
        let mirror = layout_mode_entity(&app.layout_modes, Preset::Mirror).unwrap();

        let _ = <DisplayApp as cosmic::Application>::update(&mut app, Message::LayoutMode(mirror));

        assert_eq!(
            app.mirror_dialog.as_ref().unwrap().plan,
            Err(MirrorError::TooFewOutputs)
        );
        assert!(<DisplayApp as cosmic::Application>::dialog(&app).is_some());
        assert_eq!(app.draft.as_ref().unwrap().configuration, original);
        assert_eq!(
            app.layout_modes.active_data::<Preset>(),
            Some(&Preset::Extend)
        );
        assert!(!app.draft_dirty);

        let _ = <DisplayApp as cosmic::Application>::update(&mut app, Message::CancelMirror);

        assert!(app.mirror_dialog.is_none());
        assert_eq!(app.draft.as_ref().unwrap().configuration, original);
        assert_eq!(
            app.layout_modes.active_data::<Preset>(),
            Some(&Preset::Extend)
        );

        let _ = <DisplayApp as cosmic::Application>::update(&mut app, Message::LayoutMode(mirror));
        let _ = <DisplayApp as cosmic::Application>::update(
            &mut app,
            Message::ToggleMirrorOutput(OutputId(2), true),
        );
        assert!(
            app.mirror_dialog
                .as_ref()
                .is_some_and(|dialog| dialog.plan.is_ok())
        );
        let _ = <DisplayApp as cosmic::Application>::update(&mut app, Message::AcceptMirror);

        assert!(app.mirror_dialog.is_none());
        assert_eq!(
            configuration_layout_mode(&app.draft.as_ref().unwrap().configuration),
            Preset::Mirror
        );
        assert_eq!(
            app.layout_modes.active_data::<Preset>(),
            Some(&Preset::Mirror)
        );
        assert!(app.draft_dirty);
    }

    #[test]
    fn semantic_draft_dirty_state_tracks_edits_and_restored_values() {
        let observed = snapshot(2);
        let mut draft = ConfigurationDraft::from_snapshot(&observed);

        assert!(!draft_has_changes(Some(&observed), Some(&draft)));

        let original_mode = draft.configuration.outputs[&OutputId(2)].mode;
        draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(ModeId(2));
        assert!(draft_has_changes(Some(&observed), Some(&draft)));

        draft
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = original_mode;
        assert!(!draft_has_changes(Some(&observed), Some(&draft)));
    }

    #[test]
    fn active_mirror_with_hidden_target_properties_is_not_dirty() {
        let mut observed = snapshot(2);
        let source_position = observed.outputs[&OutputId(1)].position;
        let target = observed.outputs.get_mut(&OutputId(2)).unwrap();
        target.current_mode = None;
        target.position = source_position;
        target.mirroring = Some(OutputId(1));
        let mut draft = ConfigurationDraft::from_snapshot(&observed);
        let target = draft.configuration.outputs.get_mut(&OutputId(2)).unwrap();
        target.mode = Some(ModeId(2));
        target.position = Point { x: 1_920, y: 0 };

        assert!(!draft_has_changes(Some(&observed), Some(&draft)));
    }

    #[test]
    fn apply_requires_a_valid_dirty_recoverable_draft() {
        assert!(!apply_is_available(&TransactionState::Idle, false, &[]));
        assert!(apply_is_available(&TransactionState::Idle, true, &[]));
        assert!(!apply_is_available(
            &TransactionState::Idle,
            true,
            &[ValidationIssue::NoActiveOutput]
        ));
        assert!(!apply_is_available(
            &TransactionState::Testing {
                id: TransactionId(1)
            },
            true,
            &[]
        ));
    }

    #[test]
    fn mirror_selector_accepts_outputs_with_independent_modes() {
        let mut snapshot = snapshot(2);
        snapshot.outputs.get_mut(&OutputId(2)).unwrap().modes = vec![crate::domain::DisplayMode {
            id: ModeId(3),
            size: crate::domain::PixelSize {
                width: 1_280,
                height: 720,
            },
            refresh_millihz: 60_000,
            preferred: true,
        }];
        snapshot.outputs.get_mut(&OutputId(2)).unwrap().current_mode = Some(ModeId(3));
        let original = DisplayConfiguration::from_snapshot(&snapshot);
        let (mut app, _) = <DisplayApp as cosmic::Application>::init(
            cosmic::Core::default(),
            Flags {
                backend: BackendMode::Simulated(2),
            },
        );
        app.observed = Some(snapshot.clone());
        app.draft = Some(ConfigurationDraft::from_snapshot(&snapshot));
        let mirror = layout_mode_entity(&app.layout_modes, Preset::Mirror).unwrap();

        let _ = <DisplayApp as cosmic::Application>::update(&mut app, Message::LayoutMode(mirror));
        let _ = <DisplayApp as cosmic::Application>::update(
            &mut app,
            Message::ToggleMirrorOutput(OutputId(2), true),
        );

        assert!(app.mirror_dialog.as_ref().unwrap().plan.is_ok());
        assert!(<DisplayApp as cosmic::Application>::dialog(&app).is_some());
        assert_eq!(app.draft.as_ref().unwrap().configuration, original);
        assert_eq!(
            app.layout_modes.active_data::<Preset>(),
            Some(&Preset::Extend)
        );
    }

    #[test]
    fn stale_mirror_proposal_preserves_the_configuration() {
        let snapshot = snapshot(2);
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let mut proposal = prepare_mirror_dialog(&snapshot, &configuration, Some(OutputId(1)));
        proposal.selected.insert(OutputId(2));
        update_mirror_plan(&snapshot, &configuration, &mut proposal);
        let mut changed_snapshot = snapshot.clone();
        changed_snapshot.generation = SnapshotGeneration(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&changed_snapshot);
        let original = configuration.clone();
        let mut modes = layout_mode_model();

        assert_eq!(
            accept_mirror_proposal(&changed_snapshot, &mut configuration, &mut modes, proposal),
            Err(MirrorProposalError::Stale)
        );
        assert_eq!(configuration, original);
        assert_eq!(modes.active_data::<Preset>(), Some(&Preset::Extend));
    }

    #[test]
    fn output_change_invalidates_an_open_mirror_dialog() {
        let snapshot = snapshot(2);
        let (mut app, _) = <DisplayApp as cosmic::Application>::init(
            cosmic::Core::default(),
            Flags {
                backend: BackendMode::Simulated(2),
            },
        );
        app.mirror_dialog = Some(prepare_mirror_dialog(
            &snapshot,
            &DisplayConfiguration::from_snapshot(&snapshot),
            Some(OutputId(1)),
        ));

        app.invalidate_mirror_dialog(SnapshotGeneration(2));

        assert!(app.mirror_dialog.is_none());
        assert_eq!(app.error, Some(fl!("outputs-changed")));
    }

    #[test]
    fn mirror_change_summary_contains_only_changed_settings() {
        let mut snapshot = snapshot(2);
        for output in snapshot.outputs.values_mut() {
            output.current_mode = Some(ModeId(2));
        }
        let current = DisplayConfiguration::from_snapshot(&snapshot);
        let plan = plan_mirror(
            &snapshot,
            &current,
            &MirrorRequest {
                output_ids: vec![OutputId(1), OutputId(2)],
                preferred_source: Some(OutputId(1)),
            },
        )
        .unwrap();

        let anchor_changes =
            mirror_output_change_lines(&snapshot, &current, &plan.configuration, OutputId(1));
        let external_changes =
            mirror_output_change_lines(&snapshot, &current, &plan.configuration, OutputId(2));

        assert!(anchor_changes.is_empty());
        assert!(
            external_changes
                .iter()
                .any(|change| change.contains("Mirror source"))
        );
        assert!(
            external_changes
                .iter()
                .all(|change| !change.contains("Scale"))
        );
    }

    #[test]
    fn invalid_mirror_dialog_preserves_extend_and_the_configuration() {
        let mut snapshot = snapshot(2);
        snapshot
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .modes
            .clear();
        let configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let original = configuration.clone();
        let mut dialog = prepare_mirror_dialog(&snapshot, &configuration, Some(OutputId(1)));
        dialog.selected.insert(OutputId(2));
        update_mirror_plan(&snapshot, &configuration, &mut dialog);

        assert!(matches!(
            dialog.plan,
            Err(MirrorError::InvalidConfiguration(_))
        ));
        assert_eq!(configuration, original);
    }

    #[test]
    fn layout_mode_model_resynchronizes_from_replaced_configuration() {
        let snapshot = snapshot(2);
        let mut modes = layout_mode_model();
        let mirrored = mirror_all(&snapshot);

        sync_layout_mode(&mut modes, &mirrored);
        assert_eq!(modes.active_data::<Preset>(), Some(&Preset::Mirror));

        sync_layout_mode(&mut modes, &DisplayConfiguration::from_snapshot(&snapshot));
        assert_eq!(modes.active_data::<Preset>(), Some(&Preset::Extend));
    }

    #[test]
    fn filtered_selection_moves_to_a_visible_output_or_becomes_empty() {
        let snapshot = snapshot(3);
        let external_only = crate::arrangement::OutputVisibility {
            internal: false,
            external: true,
        };

        assert_eq!(
            visible_selection(&snapshot, Some(OutputId(1)), external_only),
            Some(OutputId(2))
        );
        assert_eq!(
            visible_selection(
                &snapshot,
                Some(OutputId(2)),
                crate::arrangement::OutputVisibility {
                    internal: false,
                    external: false,
                },
            ),
            None
        );
    }

    #[test]
    fn disabled_selection_does_not_offer_position_controls() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        configuration.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;

        assert_eq!(
            movable_selection(&configuration, Some(OutputId(1))),
            Some(OutputId(1))
        );
        assert_eq!(movable_selection(&configuration, Some(OutputId(2))), None);
    }

    #[test]
    fn unknown_outputs_follow_the_external_visibility_filter() {
        assert!(
            crate::arrangement::OutputVisibility {
                internal: false,
                external: true,
            }
            .includes(OutputKind::Unknown)
        );
    }

    #[test]
    fn identification_disables_only_system_corner_hints() {
        let mut core = cosmic::Core::default();

        disable_layer_surface_corner_hints(&mut core);

        let automatic = core.auto_corner_radius();
        assert!(automatic.contains(cosmic::core::Auto::Window));
        assert!(automatic.contains(cosmic::core::Auto::Popup));
        assert!(!automatic.contains(cosmic::core::Auto::System));
    }

    #[test]
    fn identification_deadline_is_an_independent_cleanup_fallback() {
        let now = std::time::Instant::now();
        assert!(!identification_has_expired(None, now));
        assert!(!identification_has_expired(
            Some(now + std::time::Duration::from_secs(1)),
            now,
        ));
        assert!(identification_has_expired(Some(now), now));
    }

    #[test]
    fn identification_is_available_only_in_a_coherent_idle_state() {
        assert!(identification_allowed(&TransactionState::Idle));
        assert!(!identification_allowed(&TransactionState::Testing {
            id: TransactionId(1),
        }));
        assert!(!identification_allowed(&TransactionState::Failed(
            "fixture".into()
        )));
    }

    #[test]
    fn periodic_refresh_preserves_a_locally_selected_mode() {
        let previous = snapshot(2);
        let mut local = ConfigurationDraft::from_snapshot(&previous);
        local
            .configuration
            .outputs
            .get_mut(&OutputId(2))
            .unwrap()
            .mode = Some(ModeId(2));
        let mut current = previous.clone();
        current.generation = SnapshotGeneration(2);
        let refreshed = ConfigurationDraft::from_snapshot(&current);

        rebase_draft(&mut local, &refreshed, Some(&previous), &current);

        assert_eq!(
            local.configuration.outputs[&OutputId(2)].mode,
            Some(ModeId(2))
        );
        assert_eq!(local.base_generation, SnapshotGeneration(2));
    }

    #[test]
    fn refresh_drops_disconnected_outputs_and_adds_new_outputs() {
        let previous = snapshot(2);
        let mut local = ConfigurationDraft::from_snapshot(&previous);
        local
            .configuration
            .outputs
            .get_mut(&OutputId(1))
            .unwrap()
            .mode = Some(ModeId(2));
        let current = snapshot(3);
        let refreshed = ConfigurationDraft::from_snapshot(&current);
        rebase_draft(&mut local, &refreshed, Some(&previous), &current);
        assert_eq!(local.configuration.outputs.len(), 3);
        assert_eq!(
            local.configuration.outputs[&OutputId(1)].mode,
            Some(ModeId(2))
        );
        assert!(local.configuration.outputs.contains_key(&OutputId(3)));

        let disconnected = snapshot(1);
        let refreshed = ConfigurationDraft::from_snapshot(&disconnected);
        rebase_draft(&mut local, &refreshed, Some(&current), &disconnected);
        assert_eq!(local.configuration.outputs.len(), 1);
        assert_eq!(
            local.configuration.outputs[&OutputId(1)].mode,
            Some(ModeId(2))
        );
    }

    #[test]
    fn arrangement_positions_are_applied_atomically() {
        let snapshot = snapshot(2);
        let mut configuration = DisplayConfiguration::from_snapshot(&snapshot);
        let original = configuration.clone();

        assert!(!apply_arrangement_positions(
            &mut configuration,
            &[
                (OutputId(1), Point { x: 1_920, y: 0 }),
                (OutputId(99), Point { x: 0, y: 0 }),
            ],
        ));
        assert_eq!(configuration, original);

        assert!(apply_arrangement_positions(
            &mut configuration,
            &[
                (OutputId(2), Point { x: 0, y: 40 }),
                (OutputId(1), Point { x: 1_920, y: 20 }),
            ],
        ));
        assert_eq!(
            configuration.outputs[&OutputId(1)].position,
            Point { x: 1_920, y: 20 }
        );
        assert_eq!(
            configuration.outputs[&OutputId(2)].position,
            Point { x: 0, y: 40 }
        );
    }

    #[test]
    fn overlap_message_uses_commercial_names_and_models_without_ports() {
        let mut snapshot = snapshot(2);
        let left = snapshot.outputs.get_mut(&OutputId(1)).unwrap();
        left.kind = crate::domain::OutputKind::External;
        left.identity.make = Some("Acer Technologies".into());
        left.identity.model = Some("KG251Q".into());
        left.display_name = "Acer Technologies - KG251Q - eDP-1".into();
        let right = snapshot.outputs.get_mut(&OutputId(2)).unwrap();
        right.identity.make = Some("Samsung Electric Company".into());
        right.identity.model = Some("SyncMaster".into());
        right.display_name = "Samsung Electric Company - SyncMaster - DP-4".into();

        let message = validation_issue_message(
            &snapshot,
            &ValidationIssue::Overlap(OutputId(1), OutputId(2)),
        );

        assert_eq!(
            visible_text(&message),
            "Acer - KG251Q and Samsung - SyncMaster overlap"
        );
        assert!(!message.contains("OutputId"));
        assert!(!message.contains("eDP-1"));
        assert!(!message.contains("DP-4"));
    }

    #[test]
    fn overlap_uses_laptop_literal_and_external_fallback_without_connectors() {
        let mut snapshot = snapshot(2);
        let internal = snapshot.outputs.get_mut(&OutputId(1)).unwrap();
        internal.identity.make = Some("Chimei Innolux Corporation".into());
        internal.identity.model = Some("0x153C".into());
        internal.display_name = "Chimei Innolux Corporation 0x153C eDP-1".into();
        let external = snapshot.outputs.get_mut(&OutputId(2)).unwrap();
        external.identity.make = None;
        external.identity.model = None;
        external.display_name = "DP-4".into();

        let message = validation_issue_message(
            &snapshot,
            &ValidationIssue::Overlap(OutputId(1), OutputId(2)),
        );

        assert_eq!(
            visible_text(&message),
            "Laptop display and Display 2 overlap"
        );
        assert!(!message.contains("Chimei"));
        assert!(!message.contains("0x153C"));
        assert!(!message.contains("eDP-1"));
        assert!(!message.contains("DP-4"));
    }

    #[test]
    fn failed_transaction_remains_editable_and_dismiss_clears_its_error() {
        let mut transaction = TransactionState::Failed("stale state".into());
        let mut error = Some("stale state".into());

        assert!(transaction_is_recoverable(&transaction));
        dismiss_error_state(&mut error, &mut transaction);

        assert!(error.is_none());
        assert!(matches!(transaction, TransactionState::Idle));
        assert!(transaction_is_recoverable(&transaction));
    }

    #[test]
    fn apply_generation_errors_are_localized_without_backend_wording() {
        let stale = apply_error_message(&ServiceError::Backend(
            crate::backend::BackendError::StaleGeneration,
        ));
        let changing = apply_error_message(&ServiceError::OutputStateChanging);
        let topology = apply_error_message(&ServiceError::OutputsChanged);

        assert_eq!(stale, fl!("output-state-changing"));
        assert_eq!(changing, fl!("output-state-changing"));
        assert_eq!(topology, fl!("outputs-changed"));
        assert!(!stale.contains("stale"));
    }
}
