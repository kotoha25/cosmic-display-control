// SPDX-License-Identifier: MPL-2.0

//! Compact COSMIC panel applet.

use cosmic::iced::platform_specific::shell::wayland::commands::popup::{destroy_popup, get_popup};
use cosmic::iced::{Limits, window::Id};
use cosmic::prelude::*;
use cosmic::widget;

use crate::backend::{OutputBackend, WaylandBackend};
use crate::{APPLET_ID, fl};

#[derive(Default)]
pub struct Applet {
    core: cosmic::Core,
    popup: Option<Id>,
    launch_error: Option<String>,
    outputs: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum Message {
    TogglePopup,
    PopupClosed(Id),
    OpenSettings,
    Launched(Result<(), String>),
    Summary(Result<Vec<String>, String>),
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
            },
            cosmic::iced::Task::perform(
                async {
                    let backend = WaylandBackend::connect()
                        .await
                        .map_err(|error| error.to_string())?;
                    let snapshot = backend
                        .snapshot()
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok(snapshot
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
                        .collect())
                },
                Message::Summary,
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
            .icon_button("display-symbolic")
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
            Message::Summary(result) => match result {
                Ok(outputs) => self.outputs = outputs,
                Err(error) => self.launch_error = Some(error),
            },
        }
        Task::none()
    }

    fn style(&self) -> Option<cosmic::iced::theme::Style> {
        Some(cosmic::applet::style())
    }
}
