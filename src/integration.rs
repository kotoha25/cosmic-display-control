// SPDX-License-Identifier: MPL-2.0

//! Optional desktop integrations that degrade without changing display state.

use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};
use ashpd::desktop::notification::{Button, Notification, NotificationProxy};
use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::broadcast;

use crate::domain::TransactionId;
use crate::fl;
use crate::service::{NotificationOverlay, OverlayError, OverlayRequest};

const CONFIRM_NOTIFICATION: &str = "display-confirmation";
const PROFILE_NOTIFICATION: &str = "display-profile";
const SUGGESTION_NOTIFICATION: &str = "display-profile-suggestion";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationAction {
    Keep(TransactionId),
    Revert(TransactionId),
    UndoProfile,
    OpenProfiles,
}

fn map_notification_action(
    notification_id: &str,
    action_name: &str,
    transaction: Option<u64>,
) -> Option<NotificationAction> {
    match (notification_id, action_name) {
        (CONFIRM_NOTIFICATION, "keep") => {
            transaction.map(|id| NotificationAction::Keep(TransactionId(id)))
        }
        (CONFIRM_NOTIFICATION, "revert") => {
            transaction.map(|id| NotificationAction::Revert(TransactionId(id)))
        }
        (PROFILE_NOTIFICATION, "undo-profile") => Some(NotificationAction::UndoProfile),
        (SUGGESTION_NOTIFICATION, "open-profiles") => Some(NotificationAction::OpenProfiles),
        _ => None,
    }
}

pub struct PortalNotificationOverlay {
    proxy: NotificationProxy<'static>,
    actions: broadcast::Sender<NotificationAction>,
}

impl PortalNotificationOverlay {
    /// Connects to the desktop notification portal and starts its action listener.
    ///
    /// # Errors
    ///
    /// Returns an error when the portal or its D-Bus connection is unavailable.
    pub async fn connect() -> Result<Self, OverlayError> {
        let proxy = NotificationProxy::new()
            .await
            .map_err(|error| OverlayError(error.to_string()))?;
        let listener = NotificationProxy::new()
            .await
            .map_err(|error| OverlayError(error.to_string()))?;
        let (actions, _) = broadcast::channel(16);
        let sender = actions.clone();
        tokio::spawn(async move {
            let Ok(mut stream) = listener.receive_action_invoked().await else {
                return;
            };
            while let Some(action) = stream.next().await {
                let transaction = action
                    .parameter()
                    .first()
                    .and_then(|value| value.downcast_ref::<u64>().ok());
                if let Some(action) =
                    map_notification_action(action.id(), action.name(), transaction)
                {
                    let _ = sender.send(action);
                } else {
                    tracing::debug!(
                        notification = action.id(),
                        action = action.name(),
                        transaction,
                        "ignoring unrelated or stale notification action"
                    );
                }
            }
        });
        Ok(Self { proxy, actions })
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<NotificationAction> {
        self.actions.subscribe()
    }
}

#[async_trait]
impl NotificationOverlay for PortalNotificationOverlay {
    async fn show(&self, request: OverlayRequest) -> Result<(), OverlayError> {
        match request {
            OverlayRequest::Confirm {
                transaction,
                seconds_remaining,
            } => {
                let title = fl!("notification-confirm-title");
                let body = fl!("notification-confirm-body", seconds = seconds_remaining);
                let keep = fl!("keep-changes");
                let revert = fl!("revert");
                self.proxy
                    .add_notification(
                        CONFIRM_NOTIFICATION,
                        Notification::new(title.as_str())
                            .body(body.as_str())
                            .button(Button::new(keep.as_str(), "keep").target(transaction.0))
                            .button(Button::new(revert.as_str(), "revert").target(transaction.0)),
                    )
                    .await
                    .map_err(|error| OverlayError(error.to_string()))?;
            }
            OverlayRequest::ProfileSuggested { name, .. } => {
                let title = fl!("notification-profile-suggested-title");
                let body = fl!("notification-profile-suggested-body", name = name);
                let review = fl!("notification-review-profile");
                self.proxy
                    .add_notification(
                        SUGGESTION_NOTIFICATION,
                        Notification::new(title.as_str())
                            .body(body.as_str())
                            .button(Button::new(review.as_str(), "open-profiles")),
                    )
                    .await
                    .map_err(|error| OverlayError(error.to_string()))?;
            }
            OverlayRequest::ProfileApplied {
                name,
                undo_available,
                ..
            } => {
                let title = fl!("notification-profile-applied-title");
                let body = fl!("notification-profile-applied-body", name = name);
                let mut notification = Notification::new(title.as_str()).body(body.as_str());
                if undo_available {
                    let undo = fl!("notification-undo-profile");
                    notification = notification.button(Button::new(undo.as_str(), "undo-profile"));
                }
                self.proxy
                    .add_notification(PROFILE_NOTIFICATION, notification)
                    .await
                    .map_err(|error| OverlayError(error.to_string()))?;
            }
            OverlayRequest::Dismiss => {
                for id in [
                    CONFIRM_NOTIFICATION,
                    PROFILE_NOTIFICATION,
                    SUGGESTION_NOTIFICATION,
                ] {
                    let _ = self.proxy.remove_notification(id).await;
                }
            }
        }
        Ok(())
    }

    fn supports_actions(&self) -> bool {
        true
    }
}

/// Opens the portal file chooser and reads a selected profile.
///
/// # Errors
///
/// Returns an error when the portal fails or the selected local file cannot be read.
pub async fn choose_profile_to_import() -> Result<Option<Vec<u8>>, OverlayError> {
    let title = fl!("profile-import");
    let response = SelectedFiles::open_file()
        .title(title.as_str())
        .accept_label(title.as_str())
        .modal(true)
        .filter(FileFilter::new("JSON").glob("*.json"))
        .send()
        .await
        .map_err(|error| OverlayError(error.to_string()))?
        .response();
    let files = match response {
        Ok(files) => files,
        Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => return Ok(None),
        Err(error) => return Err(OverlayError(error.to_string())),
    };
    let Some(url) = files.uris().first() else {
        return Ok(None);
    };
    let path = url
        .to_file_path()
        .map_err(|()| OverlayError("the selected profile is not a local file".into()))?;
    tokio::fs::read(path)
        .await
        .map(Some)
        .map_err(|error| OverlayError(error.to_string()))
}

/// Opens the portal file chooser and writes a profile to the selected destination.
///
/// # Errors
///
/// Returns an error when the portal fails or the selected local file cannot be written.
pub async fn choose_profile_export_destination(
    suggested_name: &str,
    bytes: &[u8],
) -> Result<bool, OverlayError> {
    let title = fl!("profile-export");
    let response = SelectedFiles::save_file()
        .title(title.as_str())
        .accept_label(title.as_str())
        .current_name(suggested_name)
        .modal(true)
        .filter(FileFilter::new("JSON").glob("*.json"))
        .send()
        .await
        .map_err(|error| OverlayError(error.to_string()))?
        .response();
    let files = match response {
        Ok(files) => files,
        Err(ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)) => return Ok(false),
        Err(error) => return Err(OverlayError(error.to_string())),
    };
    let Some(url) = files.uris().first() else {
        return Ok(false);
    };
    let path = url
        .to_file_path()
        .map_err(|()| OverlayError("the selected destination is not a local file".into()))?;
    tokio::fs::write(path, bytes)
        .await
        .map_err(|error| OverlayError(error.to_string()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_actions_require_the_confirmation_notification_and_transaction() {
        assert_eq!(
            map_notification_action(CONFIRM_NOTIFICATION, "keep", Some(7)),
            Some(NotificationAction::Keep(TransactionId(7)))
        );
        assert_eq!(
            map_notification_action(CONFIRM_NOTIFICATION, "revert", Some(7)),
            Some(NotificationAction::Revert(TransactionId(7)))
        );
        assert_eq!(
            map_notification_action(PROFILE_NOTIFICATION, "revert", Some(7)),
            None
        );
        assert_eq!(
            map_notification_action(CONFIRM_NOTIFICATION, "revert", None),
            None
        );
    }

    #[test]
    fn profile_actions_require_their_own_notification() {
        assert_eq!(
            map_notification_action(PROFILE_NOTIFICATION, "undo-profile", None),
            Some(NotificationAction::UndoProfile)
        );
        assert_eq!(
            map_notification_action(SUGGESTION_NOTIFICATION, "open-profiles", None),
            Some(NotificationAction::OpenProfiles)
        );
        assert_eq!(
            map_notification_action(CONFIRM_NOTIFICATION, "undo-profile", None),
            None
        );
    }
}
