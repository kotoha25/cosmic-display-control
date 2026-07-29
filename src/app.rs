// SPDX-License-Identifier: MPL-2.0

//! Full COSMIC settings application.
// Declarative COSMIC view/update functions are intentionally kept together so
// every UI side effect remains visible in the application's single reducer.
#![allow(clippy::too_many_lines, clippy::missing_errors_doc)]

use std::collections::BTreeSet;
use std::sync::Arc;

use cosmic::app::Task;
use cosmic::iced::event::wayland::{Event as WaylandEvent, OutputEvent};
use cosmic::iced::event::{PlatformSpecific, listen_raw};
use cosmic::iced::window;
use cosmic::iced::{Alignment, Length, Subscription};
use cosmic::prelude::*;
use cosmic::widget;
use tokio::sync::Mutex;
use wayland_client::protocol::wl_output::WlOutput;

use crate::backend::{OutputBackend, WaylandBackend};
use crate::domain::{
    ConfigurationDraft, DisplayConfiguration, MirrorError, MirrorGroup, MirrorPlan, MirrorRequest,
    ModeId, MoveDirection, ObservedSnapshot, OutputId, OutputKind, Point, Preset, Scale,
    TransactionId, Transform, ValidationIssue, active_mirror_groups,
    configuration_matches_snapshot, display_number, extend_configuration, move_selected_positions,
    plan_mirror, rebase_draft, validate,
};
use crate::identification::{
    IDENTIFICATION_DURATION, WaylandOutputRegistry, hide_surface, show_surface,
};
use crate::persistence::{FileConfigurationStore, MemoryConfigurationStore};
use crate::service::{DisplayService, NoopOverlay, ServiceError, TokioClock, TransactionState};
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

#[derive(Debug, Clone)]
pub enum Message {
    Ready(Result<ReadyState, String>),
    Select(OutputId),
    Toggle(OutputId, bool),
    Primary(OutputId),
    Mode(OutputId, ModeId),
    Scale(OutputId, u16),
    Transform(OutputId, Transform),
    MoveSelected(OutputId, MoveDirection),
    Arrange(Vec<(OutputId, Point)>),
    DisplayFilter(widget::segmented_button::Entity),
    LayoutMode(widget::segmented_button::Entity),
    ToggleMirrorOutput(OutputId, bool),
    SelectMirrorSource(OutputId),
    AcceptMirror,
    CancelMirror,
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
}

#[derive(Clone)]
pub struct ReadyState {
    service: SharedService,
    snapshot: ServiceSnapshot,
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
    selected: Option<OutputId>,
    transaction: TransactionState,
    confirmation_seconds_remaining: Option<u64>,
    error: Option<String>,
    mirror_dialog: Option<MirrorDialogState>,
    identification_generation: u64,
    identification_deadline: Option<std::time::Instant>,
    identification_surfaces: Vec<(window::Id, String)>,
    wayland_outputs: WaylandOutputRegistry,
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

fn configuration_layout_mode(configuration: &DisplayConfiguration) -> Preset {
    if configuration
        .outputs
        .values()
        .any(|output| output.enabled && output.mirror_of.is_some())
    {
        Preset::Mirror
    } else {
        Preset::Extend
    }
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
        let service = DisplayService::new(
            backend,
            store,
            Arc::new(TokioClock::default()),
            Arc::new(NoopOverlay),
        )
        .await
        .map_err(|error| error.to_string())?;
        let snapshot = service_snapshot(&service);
        Ok(ReadyState {
            service: Arc::new(Mutex::new(service)),
            snapshot,
        })
    }

    fn replace_snapshot(&mut self, snapshot: ServiceSnapshot) {
        self.invalidate_mirror_dialog(snapshot.observed.generation);
        self.observed = Some(snapshot.observed);
        self.draft = Some(snapshot.draft);
        self.refresh_draft_dirty();
        self.transaction = snapshot.transaction;
        self.confirmation_seconds_remaining = snapshot.confirmation_seconds_remaining;
        self.sync_layout_mode();
        self.ensure_valid_selection();
    }

    fn refresh_snapshot(&mut self, snapshot: ServiceSnapshot) {
        self.invalidate_mirror_dialog(snapshot.observed.generation);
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

    fn ensure_valid_selection(&mut self) {
        let visibility = output_visibility(&self.display_filters);
        self.selected = self
            .observed
            .as_ref()
            .and_then(|snapshot| visible_selection(snapshot, self.selected, visibility));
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
        let modes = output.modes.iter().fold(
            widget::column::with_capacity(output.modes.len()).spacing(4),
            |column, mode| {
                let label = format!(
                    "{} × {} @ {:.2} Hz{}",
                    mode.size.width,
                    mode.size.height,
                    f64::from(mode.refresh_millihz) / 1_000.0,
                    if Some(mode.id) == configured.mode {
                        format!(" · {}", fl!("selected"))
                    } else {
                        String::new()
                    }
                );
                column.push(widget::button::text(label).on_press(Message::Mode(id, mode.id)))
            },
        );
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
            .push(widget::text::body(fl!("orientation")))
            .push(widget::button::text("0°").on_press(Message::Transform(id, Transform::Normal)))
            .push(widget::button::text("90°").on_press(Message::Transform(id, Transform::Rotate90)))
            .push(
                widget::button::text("180°").on_press(Message::Transform(id, Transform::Rotate180)),
            )
            .push(
                widget::button::text("270°").on_press(Message::Transform(id, Transform::Rotate270)),
            );
        widget::settings::section()
            .title(crate::i18n::output_name(output))
            .add(widget::settings::item(
                fl!("enabled"),
                widget::toggler(configured.enabled)
                    .on_toggle(move |value| Message::Toggle(id, value)),
            ))
            .add(widget::settings::item(
                fl!("current-mode"),
                if output.modes.is_empty() {
                    Element::from(widget::text::body(fl!("mode-unavailable")))
                } else {
                    Element::from(modes)
                },
            ))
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
                selected: None,
                transaction: TransactionState::Idle,
                confirmation_seconds_remaining: None,
                error: None,
                mirror_dialog: None,
                identification_generation: 0,
                identification_deadline: None,
                identification_surfaces: Vec::new(),
                wayland_outputs: WaylandOutputRegistry::default(),
            },
            cosmic::iced::Task::perform(Self::initialize(flags.backend), Message::Ready)
                .map(cosmic::Action::App),
        )
    }

    fn dialog(&self) -> Option<Element<'_, Message>> {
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
        let layout = widget::Canvas::new(crate::arrangement::Arrangement {
            snapshot,
            configuration: &draft.configuration,
            visibility: output_visibility(&self.display_filters),
            selected: self.selected,
        })
        .width(Length::Fill)
        .height(Length::Fixed(280.0));
        let arrangement_panel = widget::container(
            widget::column::with_capacity(2)
                .spacing(8)
                .push(widget::text::body(fl!("drag-hint")))
                .push(layout),
        )
        .padding([12, 16])
        .width(Length::Fill)
        .class(cosmic::theme::Container::Card);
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
        let identify = widget::button::text(fl!("identify"));
        preset_controls.push(if self.identification_ready() {
            identify.on_press(Message::Identify).into()
        } else {
            identify.into()
        });
        let presets = widget::flex_row(preset_controls)
            .spacing(8)
            .align_items(Alignment::Center)
            .width(Length::Fill);
        let nudge = self.selected.map(|id| {
            widget::row::with_capacity(5)
                .spacing(8)
                .push(widget::text::body(fl!("keyboard-position")))
                .push(
                    widget::button::text("←")
                        .on_press(Message::MoveSelected(id, MoveDirection::Left)),
                )
                .push(
                    widget::button::text("→")
                        .on_press(Message::MoveSelected(id, MoveDirection::Right)),
                )
                .push(
                    widget::button::text("↑")
                        .on_press(Message::MoveSelected(id, MoveDirection::Up)),
                )
                .push(
                    widget::button::text("↓")
                        .on_press(Message::MoveSelected(id, MoveDirection::Down)),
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
            .push(widget::text::title1(fl!("app-title")))
            .push(arrangement_panel)
            .push(presets);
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
                    self.replace_snapshot(ready.snapshot);
                }
                Err(error) => self.error = Some(error),
            },
            Message::Select(id) => self.selected = Some(id),
            Message::Toggle(id, value) => {
                if self.editing_allowed()
                    && let Some(draft) = &mut self.draft
                    && let Some(output) = draft.configuration.outputs.get_mut(&id)
                {
                    output.enabled = value;
                    self.draft_dirty = true;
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
            Message::Mode(id, mode) => {
                if self.editing_allowed()
                    && let Some(draft) = &mut self.draft
                    && let Some(output) = draft.configuration.outputs.get_mut(&id)
                {
                    output.mode = Some(mode);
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
    }
}

#[derive(Clone, Copy)]
enum ServiceOperation {
    Confirm,
    Revert,
    RefreshAndTick,
    DismissFailure,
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
                ServiceOperation::Revert => service.revert().await,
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
    fn layout_mode_classification_reflects_explicit_active_mirroring() {
        let observed = snapshot(3);
        let extended = DisplayConfiguration::from_snapshot(&observed);
        assert_eq!(configuration_layout_mode(&extended), Preset::Extend);

        let mut mirrored = mirror_all(&observed);
        assert_eq!(configuration_layout_mode(&mirrored), Preset::Mirror);

        mirrored.outputs.get_mut(&OutputId(2)).unwrap().enabled = false;
        mirrored.outputs.get_mut(&OutputId(3)).unwrap().enabled = false;
        assert_eq!(configuration_layout_mode(&mirrored), Preset::Extend);
        assert_eq!(
            configuration_layout_mode(&DisplayConfiguration::from_snapshot(&snapshot(1))),
            Preset::Extend
        );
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
