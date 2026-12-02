//! Wire shapes returned by Microsoft Graph.
//!
//! Only fields the adapter consumes are modelled; unknown fields are ignored so
//! a Graph service update does not break the parser. Everything is
//! `pub(crate)`: the public surface is the [`MailSource`](crate::types::MailSource)
//! implementation, not Graph's JSON.

use serde::Deserialize;
use serde_json::Value;

/// One page of a Graph collection.
#[derive(Clone, Debug, Deserialize)]
#[serde(bound(deserialize = "T: serde::Deserialize<'de>"))]
pub(crate) struct GraphPage<T> {
    #[serde(default)]
    pub value: Vec<T>,
}

/// One delta page: either more history (`nextLink`) or a new baseline
/// (`deltaLink`).
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct GraphDeltaPage {
    #[serde(default)]
    pub value: Vec<Value>,
    #[serde(rename = "@odata.nextLink")]
    pub next_link: Option<String>,
    #[serde(rename = "@odata.deltaLink")]
    pub delta_link: Option<String>,
}

/// A message header as Graph exposes it.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GraphHeader {
    pub name: Option<String>,
    pub value: Option<String>,
}

/// An email address plus display name.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct GraphEmailAddress {
    pub name: Option<String>,
    pub address: Option<String>,
}

/// A recipient wrapper.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct GraphRecipient {
    #[serde(rename = "emailAddress")]
    pub email_address: Option<GraphEmailAddress>,
}

/// A message body: `html` or `text`.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct GraphBody {
    #[serde(rename = "contentType")]
    pub content_type: Option<String>,
    pub content: Option<String>,
}

/// A message as returned by delta/list/detail.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GraphMessage {
    pub id: String,
    #[serde(rename = "parentFolderId")]
    pub parent_folder_id: Option<String>,
    #[serde(rename = "internetMessageId")]
    pub internet_message_id: Option<String>,
    #[serde(rename = "conversationId")]
    pub conversation_id: Option<String>,
    pub subject: Option<String>,
    #[serde(rename = "receivedDateTime")]
    pub received_date_time: Option<String>,
    #[serde(rename = "sentDateTime")]
    pub sent_date_time: Option<String>,
    #[serde(rename = "hasAttachments")]
    pub has_attachments: Option<bool>,
    #[serde(rename = "isRead")]
    pub is_read: Option<bool>,
    pub body: Option<GraphBody>,
    #[serde(rename = "bodyPreview")]
    pub body_preview: Option<String>,
    #[serde(rename = "from")]
    pub from: Option<GraphRecipient>,
    #[serde(rename = "toRecipients", default)]
    pub to_recipients: Vec<GraphRecipient>,
    #[serde(rename = "ccRecipients", default)]
    pub cc_recipients: Vec<GraphRecipient>,
    #[serde(rename = "internetMessageHeaders", default)]
    pub internet_message_headers: Vec<GraphHeader>,
}

/// A mail folder.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GraphFolder {
    pub id: String,
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
    #[serde(rename = "wellKnownName")]
    pub well_known_name: Option<String>,
    #[serde(rename = "unreadItemCount")]
    pub unread_item_count: Option<i64>,
}

/// Attachment metadata (and optionally its base64 bytes).
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GraphAttachment {
    pub id: String,
    pub name: Option<String>,
    #[serde(rename = "contentType")]
    pub content_type: Option<String>,
    pub size: Option<u64>,
    #[serde(rename = "isInline")]
    pub is_inline: Option<bool>,
    #[serde(rename = "contentBytes")]
    pub content_bytes: Option<String>,
}

/// One search hit location.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GraphSearchHit {
    pub id: String,
    #[serde(rename = "parentFolderId")]
    pub parent_folder_id: Option<String>,
}

/// Location returned by `POST /me/messages/{id}/move`.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GraphMoveResult {
    pub id: String,
    #[serde(rename = "parentFolderId")]
    pub parent_folder_id: Option<String>,
}

/// Graph's standard error envelope.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GraphErrorBody {
    pub error: GraphErrorDetail,
}

/// The `error` object inside [`GraphErrorBody`].
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct GraphErrorDetail {
    pub code: Option<String>,
    pub message: Option<String>,
}

impl GraphErrorBody {
    /// A readable, single-line error text (no secret ever reaches this struct).
    #[must_use]
    pub(crate) fn readable(&self) -> String {
        match (&self.error.code, &self.error.message) {
            (Some(code), Some(message)) => format!("{code}: {message}"),
            (Some(code), None) => code.clone(),
            (None, Some(message)) => message.clone(),
            (None, None) => "Graph 返回了未分类错误".to_owned(),
        }
    }
}
