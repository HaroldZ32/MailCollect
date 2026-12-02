//! M2 global mailbox search wire types (API contract §15.5).

use serde::{Deserialize, Serialize};

use crate::api::MessageListItem;

/// Optional literal text and filters for `GET /api/search`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalSearchQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SearchSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One sender in the filtered hit set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonFacet {
    pub email: String,
    pub count: u64,
}

/// One real folder in the filtered hit set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderFacet {
    pub account_id: String,
    pub folder_id: String,
    pub path: String,
    pub count: u64,
}

/// One sending date in the profile timezone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DateFacet {
    pub date: String,
    pub count: u64,
}

/// Counts for all matching rows before pagination.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFacets {
    pub people: Vec<PersonFacet>,
    pub folders: Vec<FolderFacet>,
    pub dates: Vec<DateFacet>,
}

/// A page of hits and facets for the current search scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalSearchResponse {
    pub items: Vec<MessageListItem>,
    pub next_cursor: Option<String>,
    pub facets: SearchFacets,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SearchSource>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "explicit_fallback"
    )]
    pub fallback: Option<Option<SearchFallback>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSource {
    Local,
    Server,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchFallback {
    Unsupported,
    Unavailable,
    Timeout,
    Incomplete,
}

fn explicit_fallback<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<Option<Option<SearchFallback>>, D::Error> {
    Option::deserialize(value).map(Some)
}
