//! HTTP and guest JSON types for extension ABI v1.

use serde::{Deserialize, Serialize};

pub const CHANGE_EVENT: &str = "extensions-changed";
pub const MAX_MANIFEST: usize = 32 * 1024;
pub const MAX_MODULE: usize = 4 * 1024 * 1024;
pub const MAX_CALL: usize = 256 * 1024;
pub const MAX_COLUMN_ROWS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Capability {
    #[serde(rename = "ui.command")]
    Command,
    #[serde(rename = "mail.column")]
    Column,
    #[serde(rename = "compose.transform")]
    Transform,
}

impl Capability {
    pub const ALL: [Self; 3] = [Self::Command, Self::Column, Self::Transform];

    pub const fn export(self) -> &'static str {
        match self {
            Self::Command => "mc_command",
            Self::Column => "mc_column",
            Self::Transform => "mc_compose",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Command => "运行命令 · 不读取邮件",
            Self::Column => "邮件列表列 · 读取列表元数据",
            Self::Transform => "撰写变换 · 读取所选正文",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Placement {
    Toolbar,
    Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub id: String,
    pub label: String,
    pub placement: Placement,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub api_version: u8,
    pub id: String,
    pub name: String,
    pub version: String,
    pub permissions: Vec<Capability>,
    pub commands: Vec<Command>,
    pub columns: Vec<Hook>,
    pub transforms: Vec<Hook>,
}

impl Manifest {
    pub fn has_hook(&self, capability: Capability, id: &str) -> bool {
        match capability {
            Capability::Command => self.commands.iter().any(|entry| entry.id == id),
            Capability::Column => self.columns.iter().any(|entry| entry.id == id),
            Capability::Transform => self.transforms.iter().any(|entry| entry.id == id),
        }
    }

    pub fn capabilities(&self) -> impl Iterator<Item = Capability> {
        [
            (!self.commands.is_empty(), Capability::Command),
            (!self.columns.is_empty(), Capability::Column),
            (!self.transforms.is_empty(), Capability::Transform),
        ]
        .into_iter()
        .filter_map(|(present, capability)| present.then_some(capability))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionView {
    pub manifest: Manifest,
    pub enabled: bool,
    pub grants: Vec<Capability>,
}

impl ExtensionView {
    pub fn ready(&self) -> bool {
        self.enabled && self.can_enable()
    }

    pub fn can_enable(&self) -> bool {
        self.manifest.capabilities().next().is_some()
            && self
                .manifest
                .permissions
                .iter()
                .all(|item| self.grants.contains(item))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub grants: Option<Vec<Capability>>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionBody {
    pub extension: ExtensionView,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtensionList {
    pub items: Vec<ExtensionView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandHook {
    pub extension_id: String,
    pub id: String,
    pub label: String,
    pub placement: Placement,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedHook {
    pub extension_id: String,
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Hooks {
    pub commands: Vec<CommandHook>,
    pub columns: Vec<NamedHook>,
    pub transforms: Vec<NamedHook>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandInput {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandResult {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub notice: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookResult<T> {
    pub result: T,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ColumnRequest {
    pub message_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnInput {
    pub subject: String,
    pub from_name: Option<String>,
    pub from_email: String,
    pub sent_at: String,
    pub is_read: bool,
    pub has_attachments: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColumnOutput {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnItem {
    pub message_id: String,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnResults {
    pub items: Vec<ColumnItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComposeText {
    pub subject: String,
    pub body_text: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub body_html: Option<String>,
}
