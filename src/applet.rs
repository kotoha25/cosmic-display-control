// SPDX-License-Identifier: MPL-2.0

//! Compact COSMIC panel applet.
#![allow(clippy::too_many_lines)]

use std::sync::{Arc, Mutex as StandardMutex};

use cosmic::iced::platform_specific::shell::wayland::commands::popup::{destroy_popup, get_popup};
use cosmic::iced::{Limits, Subscription, window::Id};
use cosmic::prelude::*;
use cosmic::widget;
use tokio::sync::Mutex;

use crate::backend::{OutputBackend, WaylandBackend};
use crate::domain::TransactionId;
use crate::integration::{NotificationAction, PortalNotificationOverlay};
use crate::persistence::FileConfigurationStore;
use crate::profile::ProfileId;
use crate::service::{
    DisplayService, NoopOverlay, NotificationOverlay, TokioClock, TransactionState,
};
use crate::{APPLET_ID, fl};

type NotificationActions = Arc<StandardMutex<tokio::sync::broadcast::Receiver<NotificationAction>>>;

pub struct Applet {
    core: cosmic::Core,
    popup: Option<Id>,
    launch_error: Option<String>,
    outputs: Vec<String>,
    profiles: Vec<(ProfileId, String, bool)>,
    service: Option<Arc<Mutex<DisplayService>>>,
    transaction: TransactionState,
    seconds_remaining: Option<u64>,
    notification_actions: Option<NotificationActions>,
}

#[derive(Debug, Clone)]
pub enum Message {
    TogglePopup,
    PopupClosed(Id),
    OpenSettings,
    Launched(Result<(), String>),
    Ready(Result<AppletReady, String>),
    ApplyProfile(ProfileId),
    ServiceChanged(Result<AppletSnapshot, String>),
    Keep,
    Revert,
    Tick,
}

#[derive(Clone)]
pub struct AppletReady {
    service: Arc<Mutex<DisplayService>>,
    snapshot: AppletSnapshot,
    notification_actions: Option<NotificationActions>,
}

impl std::fmt::Debug for AppletReady {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppletReady")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct AppletSnapshot {
    outputs: Vec<String>,
    profiles: Vec<(ProfileId, String, bool)>,
    transaction: TransactionState,
    seconds_remaining: Option<u64>,
}

impl cosmic::Application for Applet {
    type Executor = cosmic::executor::Default;
    type Flags = ();
    type Message = Message;

    const APP_ID: &'static str = APPLET_ID;

    fn core(&self) -> &cosmic::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::Core {
        &mut self.core
    }

    fn init(core: cosmic::Core, _flags: ()) -> (Self, Task<cosmic::Action<Message>>) {
        (
            Self {
                core,
                popup: None,
                launch_error: None,
                outputs: Vec::new(),
                profiles: Vec::new(),
                service: None,
                transaction: TransactionState::Idle,
                seconds_remaining: None,
                notification_actions: None,
            },
            cosmic::iced::Task::perform(
                async {
                    let backend: Arc<dyn OutputBackend> = Arc::new(
                        WaylandBackend::connect()
                            .await
                            .map_err(|error| error.to_string())?,
                    );
                    let store = Arc::new(
                        FileConfigurationStore::for_current_user()
                            .map_err(|error| error.to_string())?,
                    );
                    let (overlay, notification_actions): (
                        Arc<dyn NotificationOverlay>,
                        Option<NotificationActions>,
                    ) = match PortalNotificationOverlay::connect().await {
                        Ok(portal) => {
                            let receiver = Arc::new(StandardMutex::new(portal.subscribe()));
                            (Arc::new(portal), Some(receiver))
                        }
                        Err(error) => {
                            tracing::warn!(%error, "desktop notifications are unavailable");
                            (Arc::new(NoopOverlay), None)
                        }
                    };
                    let service = DisplayService::new(
                        backend,
                        store,
                        Arc::new(TokioClock::default()),
                        overlay,
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                    let snapshot = applet_snapshot(&service);
                    Ok(AppletReady {
                        service: Arc::new(Mutex::new(service)),
                        snapshot,
                        notification_actions,
                    })
                },
                Message::Ready,
            )
            .map(cosmic::Action::App),
        )
    }

    fn on_close_requested(&self, id: Id) -> Option<Message> {
        Some(Message::PopupClosed(id))
    }

    fn view(&self) -> Element<'_, Message> {
        self.core
            .applet
            .icon_button("preferences-desktop-display-symbolic")
            .on_press(Message::TogglePopup)
            .into()
    }

    fn view_window(&self, _id: Id) -> Element<'_, Message> {
        let mut content = widget::list_column()
            .add(widget::text::title4(fl!("app-title")))
            .add(widget::text::body(fl!("applet-summary")));
        if self.outputs.is_empty() {
            content = content.add(widget::text::caption(fl!("loading")));
        } else {
            for output in &self.outputs {
                content = content.add(widget::text::body(output.clone()));
            }
        }
        if self.profiles.is_empty() {
            content = content.add(widget::text::caption(fl!("profiles-empty")));
        } else {
            content = content.add(widget::text::title4(fl!("profiles-title")));
            for (id, name, applicable) in &self.profiles {
                let button = widget::button::text(name.clone());
                content = content.add(if *applicable {
                    button.on_press(Message::ApplyProfile(*id))
                } else {
                    button
                });
            }
        }
        if matches!(
            self.transaction,
            TransactionState::AwaitingConfirmation { .. }
        ) {
            let seconds = self
                .seconds_remaining
                .map_or_else(|| "—".to_string(), |seconds| seconds.to_string());
            content = content
                .add(widget::text::body(format!(
                    "{} {seconds} {}",
                    fl!("confirm-countdown"),
                    fl!("seconds")
                )))
                .add(widget::button::suggested(fl!("keep-changes")).on_press(Message::Keep))
                .add(widget::button::destructive(fl!("revert")).on_press(Message::Revert));
        }
        content = content
            .add(widget::button::suggested(fl!("open-settings")).on_press(Message::OpenSettings));
        if let Some(error) = &self.launch_error {
            content = content.add(widget::text::caption(error.clone()));
        }
        self.core.applet.popup_container(content).into()
    }

    fn update(&mut self, message: Message) -> Task<cosmic::Action<Message>> {
        match message {
            Message::TogglePopup => {
                return if let Some(id) = self.popup.take() {
                    destroy_popup(id)
                } else {
                    let Some(parent) = self.core.main_window_id() else {
                        self.launch_error = Some(fl!("window-unavailable"));
                        return Task::none();
                    };
                    let id = Id::unique();
                    self.popup = Some(id);
                    let mut settings = self
                        .core
                        .applet
                        .get_popup_settings(parent, id, None, None, None);
                    settings.positioner.size_limits = Limits::NONE
                        .min_width(300.0)
                        .max_width(372.0)
                        .min_height(180.0)
                        .max_height(720.0);
                    get_popup(settings)
                };
            }
            Message::PopupClosed(id) => {
                if self.popup == Some(id) {
                    self.popup = None;
                }
            }
            Message::OpenSettings => {
                return cosmic::iced::Task::perform(
                    async {
                        tokio::process::Command::new("cosmic-display-control")
                            .spawn()
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    },
                    Message::Launched,
                )
                .map(cosmic::Action::App);
            }
            Message::Launched(result) => match result {
                Ok(()) => self.launch_error = None,
                Err(error) => self.launch_error = Some(error),
            },
            Message::Ready(result) => match result {
                Ok(ready) => {
                    self.service = Some(ready.service);
                    self.notification_actions = ready.notification_actions;
                    self.replace_snapshot(ready.snapshot);
                }
                Err(error) => self.launch_error = Some(error),
            },
            Message::ApplyProfile(id) => {
                let Some(service) = self.service.clone() else {
                    return Task::none();
                };
                return cosmic::iced::Task::perform(
                    async move {
                        let mut service = service.lock().await;
                        service
                            .prepare_profile(id)
                            .map_err(|error| error.to_string())?;
                        let draft = service.draft.clone();
                        let observed = service.observed.clone();
                        service
                            .apply_draft_from(draft, observed)
                            .await
                            .map_err(|error| error.to_string())?;
                        Ok(applet_snapshot(&service))
                    },
                    Message::ServiceChanged,
                )
                .map(cosmic::Action::App);
            }
            Message::Keep => {
                return applet_service_task(self.service.as_ref(), AppletOperation::Confirm);
            }
            Message::Revert => {
                return applet_service_task(self.service.as_ref(), AppletOperation::Revert);
            }
            Message::Tick => {
                let action = self.notification_actions.as_ref().and_then(|actions| {
                    actions
                        .try_lock()
                        .ok()
                        .and_then(|mut receiver| receiver.try_recv().ok())
                });
                match action {
                    Some(NotificationAction::Keep(transaction)) => {
                        return applet_service_task(
                            self.service.as_ref(),
                            AppletOperation::ConfirmNotification(transaction),
                        );
                    }
                    Some(NotificationAction::Revert(transaction)) => {
                        return applet_service_task(
                            self.service.as_ref(),
                            AppletOperation::RevertNotification(transaction),
                        );
                    }
                    Some(NotificationAction::UndoProfile) => {
                        return applet_service_task(self.service.as_ref(), AppletOperation::Undo);
                    }
                    Some(NotificationAction::OpenProfiles) => {
                        return self.update(Message::OpenSettings);
                    }
                    None => {}
                }
                return applet_service_task(self.service.as_ref(), AppletOperation::RefreshAndTick);
            }
            Message::ServiceChanged(result) => match result {
                Ok(snapshot) => self.replace_snapshot(snapshot),
                Err(error) => self.launch_error = Some(error),
            },
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Message> {
        cosmic::iced::time::every(std::time::Duration::from_secs(1)).map(|_| Message::Tick)
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}

impl Applet {
    fn replace_snapshot(&mut self, snapshot: AppletSnapshot) {
        self.outputs = snapshot.outputs;
        self.profiles = snapshot.profiles;
        self.transaction = snapshot.transaction;
        self.seconds_remaining = snapshot.seconds_remaining;
        self.launch_error = None;
    }
}

fn applet_snapshot(service: &DisplayService) -> AppletSnapshot {
    AppletSnapshot {
        outputs: service
            .observed
            .outputs
            .values()
            .map(|output| {
                format!(
                    "{} — {}",
                    crate::i18n::output_name(output),
                    if output.enabled {
                        fl!("enabled")
                    } else {
                        fl!("disabled")
                    }
                )
            })
            .collect(),
        profiles: service
            .profiles()
            .iter()
            .map(|profile| {
                let applicable = service.match_profile(profile.id).is_ok_and(|matched| {
                    matched.candidate.is_some() && matched.validation.is_empty()
                });
                (profile.id, profile.name.clone(), applicable)
            })
            .collect(),
        transaction: service.transaction.clone(),
        seconds_remaining: service.confirmation_seconds_remaining(),
    }
}

#[derive(Clone, Copy)]
enum AppletOperation {
    Confirm,
    Revert,
    ConfirmNotification(TransactionId),
    RevertNotification(TransactionId),
    Undo,
    RefreshAndTick,
}

fn applet_service_task(
    service: Option<&Arc<Mutex<DisplayService>>>,
    operation: AppletOperation,
) -> Task<cosmic::Action<Message>> {
    let Some(service) = service.cloned() else {
        return Task::none();
    };
    cosmic::iced::Task::perform(
        async move {
            let mut service = service.lock().await;
            let result = match operation {
                AppletOperation::Confirm => service.confirm().await,
                AppletOperation::Revert => {
                    tracing::debug!("display rollback requested from applet UI");
                    service.revert().await
                }
                AppletOperation::ConfirmNotification(transaction) => service
                    .confirm_from_notification(transaction)
                    .await
                    .map(|_| ()),
                AppletOperation::RevertNotification(transaction) => service
                    .revert_from_notification(transaction)
                    .await
                    .map(|_| ()),
                AppletOperation::Undo => service.undo_automatic_profile().await.map(|_| ()),
                AppletOperation::RefreshAndTick => match service.refresh().await {
                    Ok(()) => service.tick().await,
                    Err(error) => Err(error),
                },
            };
            result.map_err(|error| error.to_string())?;
            Ok(applet_snapshot(&service))
        },
        Message::ServiceChanged,
    )
    .map(cosmic::Action::App)
}
