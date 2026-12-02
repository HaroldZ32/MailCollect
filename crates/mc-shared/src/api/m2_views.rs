//! Unified folders and conversations (API contract §15.1).

use serde::{Deserialize, Serialize};

use crate::api::MessageListItem;
use crate::domain::FolderRole;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewMode {
    #[default]
    All,
    Unified,
    Unread,
    Favorite,
    Recent,
}

impl ViewMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unified => "unified",
            Self::Unread => "unread",
            Self::Favorite => "favorite",
            Self::Recent => "recent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewKind {
    Folder,
    Unified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderRef {
    pub id: String,
    pub account_id: String,
    pub path: String,
    pub name: String,
    pub parent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewFolder {
    pub id: String,
    pub label: String,
    pub kind: ViewKind,
    pub role: Option<FolderRole>,
    pub folders: Vec<FolderRef>,
    pub unread: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewFolders {
    pub items: Vec<ViewFolder>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum ViewRow {
    Message {
        message: MessageListItem,
    },
    Thread {
        id: String,
        account_id: String,
        latest: MessageListItem,
        message_count: u32,
        unread: u32,
        ignored: bool,
    },
}

impl ViewRow {
    pub fn latest(&self) -> &MessageListItem {
        match self {
            Self::Message { message } => message,
            Self::Thread { latest, .. } => latest,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewPage {
    pub items: Vec<ViewRow>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadView {
    pub id: String,
    pub account_id: String,
    pub subject: String,
    pub ignored: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadDetail {
    pub thread: ThreadView,
    pub items: Vec<MessageListItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateIgnored {
    pub ignored: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenedFolder {
    pub folder_id: String,
}
