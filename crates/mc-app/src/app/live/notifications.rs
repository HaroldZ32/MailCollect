use iced::{Task, window};
use mc_shared::{api::AppSettings, events::EmailEventData};

use super::{Live, Message, Page, ShellMessage, ToastQueue};
use crate::notifications::{self, BATCH_WINDOW, Flush, Target};

impl Live {
    pub(super) fn load_notification_preferences(&mut self) -> Task<ShellMessage> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        self.notification_prefs_revision = self.notification_prefs_revision.wrapping_add(1);
        let revision = self.notification_prefs_revision;
        let session = self.session;
        Task::perform(
            async move { client.get_json("/api/settings").await },
            move |result| Self::wrap(session, Message::NotificationPrefs(revision, result)),
        )
    }

    pub(super) fn set_notification_preferences(&mut self, settings: &AppSettings) {
        self.notification_prefs_revision = self.notification_prefs_revision.wrapping_add(1);
        self.notification_prefs =
            Some((settings.notifications_enabled, settings.notification_sound));
        if !settings.notifications_enabled {
            self.notifications.cancel_pending();
        }
    }

    pub(super) fn queue_notification(&mut self, event: EmailEventData) -> Task<ShellMessage> {
        let enabled = self.notification_prefs.is_some_and(|(enabled, _)| enabled);
        let Some(flush) = self.notifications.offer(event, enabled) else {
            return Task::none();
        };
        let session = self.session;
        Task::perform(tokio::time::sleep(BATCH_WINDOW), move |()| {
            Self::wrap(session, Message::NotificationFlush(flush.clone()))
        })
    }

    pub(super) fn flush_notification(&mut self, flush: &Flush) -> Task<ShellMessage> {
        let Some(batch) = self.notifications.flush(flush) else {
            return Task::none();
        };
        let Some((true, sound)) = self.notification_prefs else {
            return Task::none();
        };
        let session = self.session;
        Task::perform(notifications::display(batch, sound), move |target| {
            Self::wrap(session, Message::NotificationClicked(target))
        })
    }

    pub(super) fn notification_clicked(
        &mut self,
        target: Target,
        toasts: &mut ToastQueue,
    ) -> (Task<ShellMessage>, Option<Page>) {
        let session = self.session;
        let focus = window::latest().then(|id| {
            id.map_or_else(Task::none, |id| {
                window::minimize(id, false).chain(window::gain_focus(id))
            })
        });
        let task = self
            .mailbox
            .open_notification(target)
            .map(move |message| Self::wrap(session, Self::mailbox_message(message)));
        (Task::batch([focus, task]), self.mailbox_destination(toasts))
    }
}
