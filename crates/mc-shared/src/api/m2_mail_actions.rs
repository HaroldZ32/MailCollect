//! M2 list preferences, flags and bulk action DTOs.

use serde::{Deserialize, Serialize};

use crate::error::ApiErrorBody;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    #[default]
    Card,
    Table,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Sort {
    #[default]
    SentAt,
    From,
    Subject,
}

impl Sort {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SentAt => "sentAt",
            Self::From => "from",
            Self::Subject => "subject",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Asc,
    #[default]
    Desc,
}

impl Direction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Preferences {
    pub layout: Layout,
    pub sort: Sort,
    pub direction: Direction,
    pub filter_pinned: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct PreferencesPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<Layout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<Sort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter_pinned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub pinned_filters: Option<ViewFilters>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreferencesResponse {
    pub preferences: Preferences,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_filters: Option<ViewFilters>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Flag {
    pub is_starred: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlagReceipt {
    pub ok: bool,
    pub is_starred: bool,
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ViewFilters {
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub search: Option<String>,
    pub category_ids: Vec<String>,
    pub unread_only: bool,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub threaded: Option<bool>,
    pub include_ignored: bool,
    pub starred_only: bool,
    pub contact_only: bool,
    pub tagged_only: bool,
    pub has_attachments: bool,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "present")]
    pub body: Option<String>,
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl ViewFilters {
    /// Trims text and canonicalizes repeated categories without broadening invalid conditions.
    pub fn normalize(mut self) -> Option<Self> {
        for term in [
            &mut self.search,
            &mut self.from,
            &mut self.to,
            &mut self.subject,
            &mut self.body,
        ]
        .into_iter()
        .flatten()
        {
            if term.trim().is_empty() {
                return None;
            }
            *term = term.trim().to_owned();
        }
        for id in &mut self.category_ids {
            if id.trim().is_empty() {
                return None;
            }
            *id = id.trim().to_owned();
        }
        self.category_ids.sort_unstable();
        self.category_ids.dedup();
        Some(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum BulkAction {
    Read {
        is_read: bool,
    },
    Move {
        folder_id: String,
    },
    Delete {
        #[serde(default)]
        permanent: bool,
    },
    Archive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BulkRequest {
    Explicit(ExplicitBulk),
    View(ViewBulk),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitBulk {
    pub ids: Vec<String>,
    pub action: BulkAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ViewBulk {
    pub view_id: String,
    #[serde(default)]
    pub filters: ViewFilters,
    pub action: BulkAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkReceipt {
    pub items: Vec<BulkItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkItem {
    pub id: String,
    pub ok: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::double_option::deserialize"
    )]
    pub warning: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::double_option::deserialize"
    )]
    pub folder: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiErrorBody>,
}
