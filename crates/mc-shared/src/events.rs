//! Server-sent event envelopes pushed to the desktop client.
//!
//! Ported 1:1 from the SSE section of `packages/shared/src/api.ts` (FROZEN
//! CONTRACT).
//!
//! Wire framing (frozen by `apps/server/src/app.ts`):
//!
//! ```text
//! event: <type>
//! data: <the `data` object as JSON>
//! ```
//!
//! The very first frame after connecting is `event: ready` with `data: {}`.
//! [`ServerEvent`] models the typed `{ type, data }` pair; `event_name()` is
//! the string that goes on the `event:` line, so the server never duplicates
//! the spelling.

use serde::{Deserialize, Serialize};

use crate::api::RecomputeProgress;
use crate::domain::{OutboxStatus, SyncProgress, Task};

/// `ready` payload: the stream is established. Empty object by contract; the
/// frame is the first event after `retry` and carries no `id` (§9.1/§9.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyEventData {}

/// Why a replay gap forces a full client refresh (§9.2 `resync`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResyncReason {
    /// The server process epoch changed (restart); sequence numbers restarted.
    Epoch,
    /// The replay buffer cannot bridge the gap.
    Gap,
    /// The supplied `Last-Event-ID` / `?lastEventId=` is malformed or unknown.
    Invalid,
}

/// `resync` payload: a control frame telling the client to reload everything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResyncEventData {
    /// epoch / gap / invalid.
    pub reason: ResyncReason,
}

/// `email` payload: a newly stored message arrived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmailEventData {
    /// Local email id.
    pub id: String,
    /// Owning account id.
    pub account_id: String,
    /// Subject, for the notification toast.
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_email: Option<String>,
    /// Only live incrementally discovered mail is eligible for a notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<bool>,
}

/// `extract` payload: progress of the LLM extraction pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractEventData {
    /// Emails processed so far.
    pub done: u32,
    /// Emails in this pass.
    pub total: u32,
}

/// `error` payload: a background job failed; readable, secret-free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorEventData {
    /// Human-readable failure reason.
    pub message: String,
}

/// `device-code` payload: show this to the user, then keep waiting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCodeEventData {
    /// Account being signed in.
    pub account_id: String,
    /// Short code the user types at the verification URI.
    pub user_code: String,
    /// URI the user opens.
    pub verification_uri: String,
    /// Ready-to-show instruction line.
    pub message: String,
    /// Remaining lifetime of the code, in seconds.
    pub expires_in_seconds: u64,
}

/// `device-login` payload: the device-code flow settled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceLoginEventData {
    /// Account that was signed in.
    pub account_id: String,
    /// Whether the flow succeeded.
    pub ok: bool,
    /// Readable detail; never contains credentials.
    pub detail: String,
}

/// `classification` payload: tag set of one message after classification
/// (empty = uncategorized).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClassificationEventData {
    /// Local email id.
    pub email_id: String,
    /// Owning account id.
    pub account_id: String,
    /// Categories that now match; empty = uncategorized.
    pub category_ids: Vec<String>,
}

/// `send` payload: one outbox state-machine transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendEventData {
    /// Outbox row id.
    pub outbox_id: String,
    /// Owning account id.
    pub account_id: String,
    /// New status.
    pub status: OutboxStatus,
    /// Local "sent" mirror id once the transport accepted the message.
    pub email_id: Option<String>,
    /// Readable failure reason; never contains credentials.
    pub error: Option<String>,
}

/// M2 account receive state changed. Clients re-read the account projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSyncEventData {
    pub account_id: String,
}

/// Events from §9.2 and the additive M2 account invalidation. Serialized as
/// `{ "type": …, "data": … }`, which is the object the frozen client type
/// describes; `event_name()` yields the same string for the SSE `event:` line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "kebab-case")]
pub enum ServerEvent {
    /// Stream established; first event frame, `data: {}`, never carries an `id`.
    Ready(ReadyEventData),
    /// Sync progress for one account.
    Sync(SyncProgress),
    /// Account lifecycle changed outside a receiving round.
    AccountSync(AccountSyncEventData),
    /// A task was created, updated or decided.
    ///
    /// Boxed: [`Task`] is by far the largest payload and every other variant
    /// would otherwise carry its footprint. Serde is transparent over `Box`.
    Task(Box<Task>),
    /// A message was stored.
    Email(EmailEventData),
    /// Extraction progress.
    Extract(ExtractEventData),
    /// A background job failed.
    Error(ErrorEventData),
    /// Microsoft Graph device-code login: show this to the user, then wait.
    DeviceCode(DeviceCodeEventData),
    /// Device-code login finished.
    DeviceLogin(DeviceLoginEventData),
    /// Tag set of one message changed.
    Classification(ClassificationEventData),
    /// Rule recompute progress; `finished = true` ends this run.
    Recompute(RecomputeProgress),
    /// Outbox state-machine transition.
    Send(SendEventData),
    /// Replay gap: the client must discard incremental state and reload all.
    /// Control frame; never carries an `id`.
    Resync(ResyncEventData),
    /// M2 policy invalidation. It carries no image or message data.
    RemoteContentChanged { revision: String },
    /// Refresh the declared hooks and installation state after a committed change.
    ExtensionsChanged {
        #[serde(rename = "extensionId")]
        extension_id: String,
    },
    #[serde(rename_all = "camelCase")]
    CalendarChanged { item_id: String },
    #[serde(rename_all = "camelCase")]
    InviteChanged {
        invite_id: String,
        message_id: String,
    },
    #[serde(rename_all = "camelCase")]
    CalendarReminder {
        item_id: String,
        occurrence_id: String,
        reminder_id: String,
        reminder_at: String,
    },
    /// The theme catalog or effective active selection changed.
    ThemesChanged {
        #[serde(rename = "activeId")]
        active_id: String,
    },
}

impl ServerEvent {
    /// The exact string for the SSE `event:` line (and the `type` field).
    pub const fn event_name(&self) -> &'static str {
        match self {
            Self::Ready(_) => "ready",
            Self::Sync(_) => "sync",
            Self::AccountSync(_) => "account-sync",
            Self::Task(_) => "task",
            Self::Email(_) => "email",
            Self::Extract(_) => "extract",
            Self::Error(_) => "error",
            Self::DeviceCode(_) => "device-code",
            Self::DeviceLogin(_) => "device-login",
            Self::Classification(_) => "classification",
            Self::Recompute(_) => "recompute",
            Self::Send(_) => "send",
            Self::Resync(_) => "resync",
            Self::RemoteContentChanged { .. } => "remote-content-changed",
            Self::ExtensionsChanged { .. } => crate::extensions::CHANGE_EVENT,
            Self::CalendarChanged { .. } => "calendar-changed",
            Self::InviteChanged { .. } => "invite-changed",
            Self::CalendarReminder { .. } => "calendar-reminder",
            Self::ThemesChanged { .. } => "themes-changed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{SyncPhase, SyncProgress};
    use serde_json::{Value, json};

    fn wire(value: &impl Serialize) -> Value {
        serde_json::to_value(value).expect("serializes to JSON")
    }

    #[test]
    fn sync_event_matches_the_frozen_type_and_data_shape() {
        let event = ServerEvent::Sync(SyncProgress {
            account_id: "a1".into(),
            phase: SyncPhase::Fetch,
            fetched: 10,
            stored: 8,
            message: None,
        });
        assert_eq!(
            wire(&event),
            json!({
                "type": "sync",
                "data": { "accountId": "a1", "phase": "fetch", "fetched": 10, "stored": 8 }
            })
        );
        assert_eq!(event.event_name(), "sync");
    }

    #[test]
    fn device_code_event_uses_the_kebab_case_name() {
        let event = ServerEvent::DeviceCode(DeviceCodeEventData {
            account_id: "a1".into(),
            user_code: "ABCD-EFGH".into(),
            verification_uri: "https://microsoft.com/devicelogin".into(),
            message: "输入代码".into(),
            expires_in_seconds: 900,
        });
        let value = wire(&event);
        assert_eq!(value["type"], json!("device-code"));
        assert_eq!(value["data"]["userCode"], json!("ABCD-EFGH"));
        assert_eq!(
            value["data"]["verificationUri"],
            json!("https://microsoft.com/devicelogin")
        );
        assert_eq!(value["data"]["expiresInSeconds"], json!(900));
        assert_eq!(event.event_name(), "device-code");
        let parsed: ServerEvent = serde_json::from_value(value).expect("round-trips");
        assert_eq!(parsed, event);
    }

    #[test]
    fn ready_and_resync_are_part_of_the_frozen_event_set() {
        let ready = ServerEvent::Ready(ReadyEventData {});
        assert_eq!(wire(&ready), json!({ "type": "ready", "data": {} }));
        assert_eq!(ready.event_name(), "ready");

        for (reason, wire_name) in [
            (ResyncReason::Epoch, "epoch"),
            (ResyncReason::Gap, "gap"),
            (ResyncReason::Invalid, "invalid"),
        ] {
            let resync = ServerEvent::Resync(ResyncEventData { reason });
            assert_eq!(
                wire(&resync),
                json!({ "type": "resync", "data": { "reason": wire_name } })
            );
            assert_eq!(resync.event_name(), "resync");
            let parsed: ServerEvent = serde_json::from_value(wire(&resync)).expect("parses");
            assert_eq!(parsed, resync);
        }
    }

    #[test]
    fn every_variant_name_matches_its_serialized_type_tag() {
        let events = [
            ServerEvent::Ready(ReadyEventData {}),
            ServerEvent::Resync(ResyncEventData {
                reason: ResyncReason::Invalid,
            }),
            ServerEvent::Extract(ExtractEventData { done: 1, total: 2 }),
            ServerEvent::Error(ErrorEventData {
                message: "boom".into(),
            }),
            ServerEvent::DeviceLogin(DeviceLoginEventData {
                account_id: "a1".into(),
                ok: false,
                detail: "declined".into(),
            }),
            ServerEvent::Classification(ClassificationEventData {
                email_id: "e1".into(),
                account_id: "a1".into(),
                category_ids: vec!["c1".into()],
            }),
            ServerEvent::Send(SendEventData {
                outbox_id: "o1".into(),
                account_id: "a1".into(),
                status: OutboxStatus::Failed,
                email_id: None,
                error: Some("smtp 535".into()),
            }),
            ServerEvent::Recompute(RecomputeProgress {
                job_id: "job-1".into(),
                done: 1,
                total: 2,
                finished: false,
            }),
        ];
        for event in events {
            assert_eq!(wire(&event)["type"], json!(event.event_name()));
        }
    }
}
