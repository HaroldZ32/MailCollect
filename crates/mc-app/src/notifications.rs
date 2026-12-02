//! Native new-mail notifications fed exclusively by live HTTP SSE events.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

use mc_shared::events::EmailEventData;
use notify_rust::{Notification, NotificationResponse};

pub const BATCH_WINDOW: Duration = Duration::from_secs(2);
const SEEN_CAPACITY: usize = 4096;
const ACTION_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Target {
    pub account_id: String,
    pub message_id: String,
}

#[derive(Debug, Clone)]
pub struct Flush {
    account_id: String,
    generation: u64,
}

#[derive(Default)]
pub struct Queue {
    seen: HashSet<Target>,
    recent: VecDeque<Target>,
    pending: HashMap<String, Batch>,
    generation: u64,
}

pub struct Batch {
    generation: u64,
    count: usize,
    latest: Target,
    sender: String,
    subject: String,
}

impl Queue {
    pub fn offer(&mut self, event: EmailEventData, enabled: bool) -> Option<Flush> {
        if event.notify != Some(true) {
            return None;
        }
        let target = Target {
            account_id: event.account_id,
            message_id: event.id,
        };
        if !self.seen.insert(target.clone()) {
            return None;
        }
        self.recent.push_back(target.clone());
        if self.recent.len() > SEEN_CAPACITY
            && let Some(old) = self.recent.pop_front()
        {
            self.seen.remove(&old);
        }
        if !enabled {
            return None;
        }
        let sender = event
            .from_name
            .filter(|name| !name.trim().is_empty())
            .or(event.from_email)
            .unwrap_or_default();
        let sender = safe_line(&sender, "未知发件人");
        let subject = safe_line(&event.subject, "（无主题）");
        if let Some(batch) = self.pending.get_mut(&target.account_id) {
            batch.count = batch.count.saturating_add(1);
            batch.latest = target;
            batch.sender = sender;
            batch.subject = subject;
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        let account_id = target.account_id.clone();
        let generation = self.generation;
        self.pending.insert(
            account_id.clone(),
            Batch {
                generation,
                count: 1,
                latest: target,
                sender,
                subject,
            },
        );
        Some(Flush {
            account_id,
            generation,
        })
    }

    pub fn flush(&mut self, flush: &Flush) -> Option<Batch> {
        self.pending
            .get(&flush.account_id)
            .filter(|batch| batch.generation == flush.generation)?;
        self.pending.remove(&flush.account_id)
    }

    pub fn cancel_pending(&mut self) {
        self.pending.clear();
    }

    pub fn cancel_account(&mut self, account_id: &str) {
        self.pending.remove(account_id);
    }
}

fn safe_line(text: &str, fallback: &str) -> String {
    let line: String = text
        .chars()
        .filter(|ch| !ch.is_control())
        .take(120)
        .collect();
    if line.trim().is_empty() {
        fallback.to_owned()
    } else {
        line
    }
}

fn native(batch: &Batch, sound: bool) -> Notification {
    let mut notification = Notification::new();
    let summary = if batch.count == 1 {
        "新邮件".to_owned()
    } else {
        format!("{} 封新邮件", batch.count)
    };
    let body = format!("{}\n{}", batch.sender, batch.subject);
    #[cfg(all(unix, not(target_os = "macos")))]
    let body = body
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    notification
        .appname("MailCollect")
        .summary(&summary)
        .body(&body)
        .action("default", "打开邮件")
        .timeout(10_000);
    #[cfg(all(unix, not(target_os = "macos")))]
    if sound {
        notification.sound_name("message-new-email");
    } else {
        notification.hint(notify_rust::Hint::SuppressSound(true));
    }
    #[cfg(target_os = "macos")]
    if sound {
        notification.sound_name("Ping");
    }
    #[cfg(target_os = "windows")]
    if sound {
        notification.sound_name("Mail");
    }
    notification
}

fn activation(response: &NotificationResponse) -> bool {
    response.is_default_action()
        || matches!(response, NotificationResponse::Action(label) if label == "default" || label == "打开邮件")
}

pub async fn display(batch: Batch, sound: bool) -> Option<Target> {
    let notification = native(&batch, sound);
    clicked(notification).await.then_some(batch.latest)
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn clicked(notification: Notification) -> bool {
    let Ok(handle) = notification.show_async().await else {
        tracing::debug!("native mail notification service is unavailable");
        return false;
    };
    let mut activated = false;
    if tokio::time::timeout(
        ACTION_TIMEOUT,
        handle.wait_for_action_async(|response| {
            activated = activation(response);
        }),
    )
    .await
    .is_err()
    {
        handle.close_async().await;
    }
    activated
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
async fn clicked(notification: Notification) -> bool {
    static ACTIVE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let Ok(permit) = ACTIVE.try_acquire() else {
        return false;
    };
    let (sender, receiver) = tokio::sync::oneshot::channel();
    if std::thread::Builder::new()
        .name("mail-notification".into())
        .spawn(move || {
            let _permit = permit;
            let mut activated = false;
            if let Ok(handle) = notification.show()
                && handle
                    .wait_for_response(|response: &NotificationResponse| {
                        activated = activation(response);
                    })
                    .is_err()
            {
                tracing::debug!("native mail notification response was unavailable");
            }
            if sender.send(activated).is_err() {
                tracing::trace!("mail notification action arrived after its window expired");
            }
        })
        .is_err()
    {
        tracing::debug!("could not start native notification thread");
        return false;
    }
    matches!(
        tokio::time::timeout(ACTION_TIMEOUT, receiver).await,
        Ok(Ok(true))
    )
}

#[cfg(test)]
mod tests;
