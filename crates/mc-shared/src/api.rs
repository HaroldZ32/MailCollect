//! Stable HTTP DTOs exchanged between mc-server and mc-app.
//!
//! Ported 1:1 from `packages/shared/src/api.ts` (FROZEN CONTRACT). Field names
//! are snake_case in Rust and camelCase on the wire. Optional (`?:`) fields are
//! skipped when absent; required `| null` fields still serialize as `null`.
//!
//! Nullable PATCH fields are `Option<Option<T>>` so an absent field (leave the
//! column unchanged) stays distinct from an explicit `null` (clear it).

pub mod m2_folders;
pub mod m2_mail_actions;
pub mod m2_views;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::domain::{
    AccountSendConfig, AttachmentMeta, Category, ChangeLogRow, Draft, Folder, InitState,
    LlmProtocol, MailAuthMode, MailProvider, MessageBody, OutboxItem, OutboxStatus,
    OutgoingMessage, RawEmail, Rule, Task, TaskStatus,
};
use crate::rules::RuleNode;

/// Serde adapter that keeps an explicit `null` distinguishable from an absent
/// field. Without it serde's `Option` impl collapses both to `None` and the
/// frozen PATCH semantics ("absent = leave unchanged, null = clear") are lost.
mod double_option {
    use serde::{Deserialize, Deserializer};

    /// `null` -> `Some(None)`, a value -> `Some(Some(value))`; absence is
    /// handled by `#[serde(default)]`.
    pub fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Ok(Some(Option::<T>::deserialize(deserializer)?))
    }
}

/// Serde adapters for the frozen **lenient** query-flag parsing of §5.2 / §6.1.
/// A plain `bool` would reject `"1"`/`"false"` with a 400 where the contract
/// demands a specific coercion, so the query DTOs go through these.
mod query_flag {
    use serde::{Deserialize, Deserializer};

    /// §5.2 `unreadOnly`: only `"1"` / `"true"` mean true; every other present
    /// value means false. Absent stays `None` (callers read that as false).
    pub fn truthy<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Some(raw == "1" || raw == "true"))
    }

    /// §6.1 `includeBroadcast`: only the literal `"false"` disables; every other
    /// present value means true. Absent stays `None` (callers read that as true).
    pub fn unless_false<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Some(raw != "false"))
    }
}

/// Every route lives under this prefix; `/health` is the only unauthenticated one.
pub const API_PREFIX: &str = "/api";

/* ---------------------------------- health ---------------------------------- */

/// `GET /api/health` — readiness facts (unauthenticated).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthResponse {
    /// Always `true` when the server answers.
    pub ok: bool,
    /// Frozen compatibility literal `"ok"` (§10 D12); asserted by
    /// `scripts/rust-smoke.sh`, so it must always be emitted.
    pub status: String,
    /// Crate version of `mc-server`, e.g. `"0.1.0"`.
    pub version: String,
    /// Frozen wire literal `"sqlite"` (§10 D10). It is NOT a real path and
    /// must never be parsed as one.
    pub db_path: String,
    /// Whether a user profile exists (first-run detection).
    pub has_profile: bool,
    /// Number of configured accounts.
    pub account_count: u32,
}

/* --------------------------------- payloads -------------------------------- */

/// `PUT /api/profile` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertProfileInput {
    /// Primary display name.
    pub display_name: String,
    /// Name variants that may appear in email bodies.
    pub aliases: Vec<String>,
    /// Every mailbox address that belongs to the user.
    pub emails: Vec<String>,
    /// IANA zone used for all time resolution.
    pub timezone: String,
}

/* ---------------------------------- settings ------------------------------- */

/// Wire-compatible schema version of [`AppSettings`]; the only value M1 emits.
pub const APP_SETTINGS_SCHEMA_VERSION: u8 = 1;

/// Global default for remote content (images/styles/fonts in mail HTML).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteContentDefault {
    /// Block remote content until the user allows it (default).
    #[default]
    Block,
    /// Load remote content by default.
    Allow,
}

/// Server-persisted application preferences (§3.4, D2).
///
/// Every field is defaulted on deserialization because the server MUST return
/// a complete object even when a key was never written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AppSettings {
    /// Output-only schema version; always [`APP_SETTINGS_SCHEMA_VERSION`].
    pub schema_version: u8,
    /// Theme id; default `"default"` (M3 themes).
    pub theme_id: String,
    /// Desktop notifications; default true (used from M2).
    pub notifications_enabled: bool,
    /// Notification sound; default true (used from M2).
    pub notification_sound: bool,
    /// Global remote-content default; `"block"` unless changed.
    pub remote_content_default: RemoteContentDefault,
    /// Compose HTML by default (`false` unless changed; used from M2).
    pub html_compose_default: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: APP_SETTINGS_SCHEMA_VERSION,
            theme_id: "default".to_string(),
            notifications_enabled: true,
            notification_sound: true,
            remote_content_default: RemoteContentDefault::Block,
            html_compose_default: false,
        }
    }
}

/// `GET /api/settings` / `PUT /api/settings` response envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsResponse {
    /// The complete, default-filled settings object.
    pub settings: AppSettings,
}

/// `PUT /api/settings` body: a **partial** `AppSettings` (§3.4).
///
/// `schemaVersion` is output-only, so it is deliberately not a field here and
/// unknown keys are rejected: §3.4 requires 400 for both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateSettingsInput {
    /// New theme id.
    pub theme_id: Option<String>,
    /// Toggle desktop notifications.
    pub notifications_enabled: Option<bool>,
    /// Toggle the notification sound.
    pub notification_sound: Option<bool>,
    /// New remote-content default.
    pub remote_content_default: Option<RemoteContentDefault>,
    /// Toggle the HTML-compose default.
    pub html_compose_default: Option<bool>,
}

/* --------------------------------- accounts -------------------------------- */

/// `POST /api/accounts` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAccountInput {
    /// Receive protocol.
    pub provider: MailProvider,
    /// User-facing label; omitted/blank falls back to `email` (API §4.1).
    #[serde(default)]
    pub label: String,
    /// Mailbox address.
    pub email: String,
    /// Non-secret settings: host, port, tls, mailbox, user; omitted means `{}`.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// Password / app password / refresh token. Encrypted at rest, never returned.
    pub secret: String,
    /// Outbound settings (SMTP / EWS); absent for receive-only accounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send: Option<AccountSendInput>,
}

/// `POST /api/accounts` outbound settings; the password is write-only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSendInput {
    /// SMTP host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_host: Option<String>,
    /// SMTP port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_port: Option<u16>,
    /// Implicit TLS (usually 465); absent keeps the current value / default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_secure: Option<bool>,
    /// SMTP auth user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_user: Option<String>,
    /// SMTP/EWS password. Encrypted at rest, never returned by any endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp_password: Option<String>,
    /// EWS endpoint URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ews_url: Option<String>,
    /// Outbound auth mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<MailAuthMode>,
    /// Plain-text signature (persisted to non-secret `config.signature`).
    /// Absent keeps the current value; explicit `null` clears it (§4.2).
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub signature: Option<Option<String>>,
    /// Optional sanitized HTML signature; explicit null clears it.
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub signature_html: Option<Option<String>>,
    /// `From` display name (persisted to non-secret `config.displayName`).
    /// Absent keeps the current value; explicit `null` clears it (§4.2).
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<Option<String>>,
}

/// `PATCH /api/accounts/:id` body; absent fields keep their value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAccountInput {
    /// New label.
    pub label: Option<String>,
    /// Enable / disable background sync.
    pub enabled: Option<bool>,
    /// Replacement non-secret config map.
    pub config: Option<BTreeMap<String, String>>,
    /// Outbound settings + password (the only canonical password entry point).
    pub send: Option<AccountSendInput>,
    /// Rotate the inbound password / refresh token when present.
    pub secret: Option<String>,
}

/// Live background receive state (M2 §15.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountSyncState {
    Idle,
    Syncing,
    Offline,
    Stopped,
}

/// Account row returned by the API. Never contains the secret itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    /// Stable id.
    pub id: String,
    /// Receive protocol.
    pub provider: MailProvider,
    /// User-facing label.
    pub label: String,
    /// Mailbox address.
    pub email: String,
    /// Whether background sync is enabled.
    pub enabled: bool,
    /// Whether a secret is stored.
    pub has_secret: bool,
    /// ISO 8601 stamp of the last successful sync.
    pub last_sync_at: Option<String>,
    /// ISO 8601 creation stamp.
    pub created_at: String,
    /// Parsed outbound settings; absent on legacy rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send: Option<AccountSendConfig>,
    /// Whether an SMTP/EWS password is stored for this account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_smtp_password: Option<bool>,
    /// Account plain-text signature (`None` = unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Account HTML signature, independent of its outgoing transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_html: Option<String>,
    /// `From` display name (`None` = address only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_state: Option<AccountSyncState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<String>,
}

/// `POST /api/accounts/:id/verify` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyAccountResponse {
    /// Whether the credentials / connection worked.
    pub ok: bool,
    /// Readable detail; never contains credentials.
    pub detail: String,
}

/// Autodiscover result kind: Office 365 must be redirected to Graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutodiscoverKind {
    /// Microsoft 365 / Exchange Online (use Graph device code).
    ExchangeOnline,
    /// Local Exchange 2016+ reachable over EWS.
    ExchangeOnprem,
    /// Could not tell.
    Unknown,
}

/// `POST /api/accounts/:id/autodiscover` response (re-probe an existing account).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutodiscoverResponse {
    /// Whether the probe produced a result.
    pub ok: bool,
    /// Detected deployment kind.
    pub kind: AutodiscoverKind,
    /// Discovered EWS endpoint, if any.
    pub ews_url: Option<String>,
    /// Recommended auth mode, if any.
    pub auth_mode: Option<MailAuthMode>,
    /// Readable error; never contains credentials.
    pub detail: String,
}

/// `POST /api/accounts/discover` body (pre-creation probe; needs no account id).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverAccountInput {
    /// Mailbox address; the probe runs per domain.
    pub email: String,
    /// Optional password / app password used only for the probe. Write-only.
    pub secret: Option<String>,
    /// Optional user intent hint (e.g. IMAP already chosen).
    pub provider_hint: Option<MailProvider>,
}

/// `POST /api/accounts/discover` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverAccountResponse {
    /// Whether the probe produced a result.
    pub ok: bool,
    /// Detected deployment kind.
    pub kind: AutodiscoverKind,
    /// Recommended account provider; `graph` for Office 365.
    pub provider: Option<MailProvider>,
    /// Non-secret config that can be dropped straight into the create form.
    pub config: BTreeMap<String, String>,
    /// Candidate outbound settings; `None` when they cannot be inferred.
    pub send: Option<AccountSendConfig>,
    /// Readable error; failure never blocks manual entry.
    pub detail: String,
}

/* ----------------------------------- tasks --------------------------------- */

/// `GET /api/tasks` query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskListQuery {
    /// Restrict to one status.
    pub status: Option<TaskStatus>,
    /// ISO lower bound on the task's time (dueAt / windowStart).
    pub from: Option<String>,
    /// ISO upper bound.
    pub to: Option<String>,
    /// Include broadcast-origin tasks. §6.1: only the literal `"false"`
    /// disables; every other present value means true.
    #[serde(
        default,
        deserialize_with = "query_flag::unless_false",
        skip_serializing_if = "Option::is_none"
    )]
    pub include_broadcast: Option<bool>,
}

/// Per-status task counts, used by the tasks page badge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCounts {
    /// Candidate count.
    pub candidate: u32,
    /// Confirmed count.
    pub confirmed: u32,
    /// Dismissed count.
    pub dismissed: u32,
    /// Done count.
    pub done: u32,
}

/// `GET /api/tasks` response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskListResponse {
    /// Matching tasks.
    pub items: Vec<Task>,
    /// Counts over ALL tasks, not just the filtered page.
    pub counts: TaskCounts,
}

/// `PATCH /api/tasks/:id` body.
///
/// Nullable fields are `Option<Option<T>>`: absent leaves the column
/// untouched, an explicit `null` clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTaskInput {
    /// New title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Replace or clear the detail.
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub detail: Option<Option<String>>,
    /// New lifecycle status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<TaskStatus>,
    /// Replace or clear the due date (ISO 8601).
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub due_at: Option<Option<String>>,
    /// Replace or clear the window start (ISO 8601).
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub window_start: Option<Option<String>>,
    /// Replace or clear the window end (ISO 8601).
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub window_end: Option<Option<String>>,
}

/// Bulk confirm/dismiss decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BulkDecision {
    /// Accept the tasks as personal TODOs.
    Confirm,
    /// Dismiss the tasks.
    Dismiss,
}

/// `POST /api/tasks/bulk` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkDecisionInput {
    /// Task ids to decide on.
    pub ids: Vec<String>,
    /// When set, remember the decision for the whole mailing list.
    pub list_id: Option<String>,
    /// confirm / dismiss.
    pub decision: BulkDecision,
}

/* ------------------------------------ llm ----------------------------------- */

/// `POST /api/llm/test` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmTestInput {
    /// Wire protocol.
    pub protocol: LlmProtocol,
    /// Gateway base URL.
    pub base_url: String,
    /// Model name.
    pub model: String,
    /// Key typed by the user; never echoed back.
    pub api_key: Option<String>,
}

/// `POST /api/llm/test` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmTestResponse {
    /// Whether the round-trip succeeded.
    pub ok: bool,
    /// Measured latency in milliseconds.
    pub latency_ms: u64,
    /// Readable detail.
    pub detail: String,
}

/// `POST /api/llm/configs` body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfigInput {
    /// User-facing label.
    pub label: String,
    /// Wire protocol.
    pub protocol: LlmProtocol,
    /// Gateway base URL.
    pub base_url: String,
    /// Model name.
    pub model: String,
    /// Only sent when the user types a key; never returned by the server.
    pub api_key: Option<String>,
    /// Sampling temperature.
    pub temperature: Option<f64>,
    /// Response token cap.
    pub max_tokens: Option<u32>,
    /// Whether this becomes the default provider.
    pub is_default: Option<bool>,
}

/// LLM config as returned by the API (never includes the key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfigView {
    /// Stable id.
    pub id: String,
    /// User-facing label.
    pub label: String,
    /// Wire protocol.
    pub protocol: LlmProtocol,
    /// Gateway base URL.
    pub base_url: String,
    /// Model name.
    pub model: String,
    /// Whether a key is stored.
    pub has_key: bool,
    /// Whether this is the default provider.
    pub is_default: bool,
}

/* ----------------------------------- sync ---------------------------------- */

/// `POST /api/sync` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRequest {
    /// Account to sync.
    pub account_id: String,
    /// Ignore the stored cursor and re-fetch from scratch.
    pub full: Option<bool>,
}

/// `POST /api/sync` response (the job runs in the background).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResponse {
    /// Opaque job id.
    pub job_id: String,
}

/// `POST /api/extract` body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractRequest {
    /// Restrict to one account.
    pub account_id: Option<String>,
    /// Re-run extraction over these already-stored emails.
    pub email_ids: Option<Vec<String>>,
}

/// `GET /api/sync/changes` response — the reserved cloud-sync seam.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncChangesResponse {
    /// Highest sequence number currently stored.
    pub head: i64,
    /// Ordered change rows.
    pub items: Vec<ChangeLogRow>,
}

/* -------------------------------- onboarding ------------------------------- */

/// `GET /api/onboarding` response — the persisted wizard state.
pub type OnboardingStatusResponse = InitState;

/// `PUT /api/onboarding` body; absent fields keep their value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateOnboardingInput {
    /// Mark the wizard completed.
    pub completed: Option<bool>,
    /// Mark the wizard skipped.
    pub skipped: Option<bool>,
}

/* --------------------------------- categories ------------------------------- */

/// `GET /api/categories` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryListResponse {
    /// All persisted categories.
    pub items: Vec<Category>,
}

/// `POST /api/categories` body (the name must be unique).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCategoryInput {
    /// Unique name (「未分类」 cannot be created).
    pub name: String,
    /// Route matching mail into LLM extraction.
    pub enter_todo: bool,
    /// Route matching mail to the broadcast reminder card only.
    pub broadcast: bool,
}

/// `PATCH /api/categories/:id` body; absent fields keep their value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCategoryInput {
    /// New unique name.
    pub name: Option<String>,
    /// New extraction gate.
    pub enter_todo: Option<bool>,
    /// New broadcast flag.
    pub broadcast: Option<bool>,
}

/* ----------------------------------- rules ---------------------------------- */

/// `GET /api/rules` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleListResponse {
    /// All rules in display order.
    pub items: Vec<Rule>,
}

/// `POST /api/rules` body; the target category must already exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRuleInput {
    /// Unique name.
    pub name: String,
    /// Target category id.
    pub category_id: String,
    /// Condition tree: bare v1.1 node union on the wire (R15), validated
    /// against the shared AST.
    pub tree: RuleNode,
    /// Defaults to enabled on the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Defaults to append at the end on the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i32>,
}

/// `PATCH /api/rules/:id` body; absent fields keep their value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateRuleInput {
    /// New unique name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New target category id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_id: Option<String>,
    /// New condition tree (bare v1.1 node union on the wire, R15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<RuleNode>,
    /// New enable flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// New display order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<i32>,
}

/// `POST /api/rules/reorder` body; `ids` is in display order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReorderRulesInput {
    /// Rule ids in their new order.
    pub ids: Vec<String>,
}

/// `POST /api/rules/recompute` body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecomputeRequest {
    /// Restrict to one account.
    pub account_id: Option<String>,
    /// Restrict to these emails; `None` = every stored email.
    pub email_ids: Option<Vec<String>>,
}

/// `POST /api/rules/recompute` response (the job runs in the background).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecomputeResponse {
    /// Opaque job id.
    pub job_id: String,
}

/// Recompute progress — the `recompute` SSE payload and the job-status body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecomputeProgress {
    /// Opaque job id.
    pub job_id: String,
    /// Emails processed so far.
    pub done: u32,
    /// Emails in this run.
    pub total: u32,
    /// Whether this run has finished.
    pub finished: bool,
}

/// `GET /api/rules/recompute/:jobId` response.
pub type RecomputeStatusResponse = RecomputeProgress;

/* ---------------------------------- folders --------------------------------- */

/// `GET /api/folders` query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderListQuery {
    /// Account whose folders are listed.
    pub account_id: String,
}

/// `GET /api/folders` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderListResponse {
    /// Provider folders.
    pub items: Vec<Folder>,
}

/* --------------------------------- messages -------------------------------- */

/// `GET /api/messages` query — local stored mail, paginated by folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageListQuery {
    /// Restrict to one account.
    pub account_id: Option<String>,
    /// Folder path from [`Folder::path`]; omitted = inbox.
    pub folder: Option<String>,
    /// Category filter, ANY semantics.
    pub category_ids: Option<Vec<String>>,
    /// Local search: subject / sender / body, case-insensitive for ASCII.
    pub search: Option<String>,
    /// Only unread messages. §5.2: only `"1"` / `"true"` mean true; any other
    /// present value means false.
    #[serde(
        default,
        deserialize_with = "query_flag::truthy",
        skip_serializing_if = "Option::is_none"
    )]
    pub unread_only: Option<bool>,
    /// Page size.
    pub limit: Option<u32>,
    /// Opaque cursor from the previous page.
    pub cursor: Option<String>,
}

/// One row of the mailbox list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageListItem {
    /// Local import origin, if the row was not fetched from a provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<MessageSource>,
    /// Local email id.
    pub id: String,
    /// Owning account id.
    pub account_id: String,
    /// Folder path.
    pub folder: String,
    /// Sender display name.
    pub from_name: Option<String>,
    /// Sender address.
    pub from_email: String,
    /// Subject.
    pub subject: String,
    /// Plain-text preview (quotes/signature stripped and truncated).
    pub snippet: String,
    /// ISO 8601 send stamp.
    pub sent_at: String,
    /// Read flag.
    pub is_read: bool,
    /// Star flag, returned by M2 view projections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_starred: Option<bool>,
    /// Attachment flag.
    pub has_attachments: bool,
    /// M2 mailbox junk state, absent in M1 responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_junk: Option<bool>,
    /// Matching category ids; empty = uncategorized.
    pub category_ids: Vec<String>,
}

/// `GET /api/messages` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageListResponse {
    /// Page items.
    pub items: Vec<MessageListItem>,
    /// Cursor for the next page, or `None` at the end.
    pub next_cursor: Option<String>,
}

/// `GET /api/messages/:id` response (HTML already sanitized).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageDetailResponse {
    /// Full stored message.
    pub message: RawEmail,
    /// Parsed Reply-To addresses for the M2 Reply-All action.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reply_to: Vec<String>,
    /// Sanitized bodies.
    pub body: MessageBody,
    /// Attachment metadata.
    pub attachments: Vec<AttachmentMeta>,
    /// Folder path.
    pub folder: String,
    /// Read flag.
    pub is_read: bool,
    /// M2 mailbox junk state, absent in M1 responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_junk: Option<bool>,
    /// M2 sender block status for the owning account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_blocked: Option<bool>,
    /// Category ids; empty = uncategorized.
    pub category_ids: Vec<String>,
}

/// `PATCH /api/messages/:id` body (read flag only).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMessageInput {
    /// New read flag.
    pub is_read: Option<bool>,
}

/// `POST /api/messages/:id/move` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveMessageInput {
    /// Target folder path or role name.
    pub folder: String,
}

/* -------------------------------- attachments ------------------------------- */

/// `GET /api/messages/:id/attachments` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentListResponse {
    /// Attachment metadata.
    pub items: Vec<AttachmentMeta>,
}

/// Response-header metadata for the attachment-bytes endpoint (§5.5).
///
/// The endpoint's body is the raw bytes, NOT JSON; this type only names the
/// `Content-Disposition` / `Content-Type` / `Content-Length` facts shared by
/// the server and client so neither re-derives the filename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDownloadResponse {
    /// File name (also used as the download name).
    pub filename: String,
    /// MIME type.
    pub mime_type: String,
    /// Size in bytes.
    pub size: u64,
}

/* ----------------------------------- send ----------------------------------- */

/// Result of `POST /api/send`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SendStatus {
    /// Delivered immediately.
    Sent,
    /// Queued in the outbox (offline or `queueOnly`).
    Queued,
    /// Delivery failed; the outbox row keeps the reason.
    Failed,
}

/// `POST /api/send` body — the single entry point for compose/reply/forward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageInput {
    /// Sending account.
    pub account_id: String,
    /// The message to send.
    pub message: OutgoingMessage,
    /// Draft row to delete after a successful send.
    pub draft_id: Option<String>,
    /// Enqueue without attempting delivery (offline).
    pub queue_only: Option<bool>,
    /// Client-generated dedupe key (§8.4 / D4); the server falls back to
    /// `draftId` when this is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// `POST /api/send` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageResponse {
    /// Delivery outcome.
    pub status: SendStatus,
    /// Outbox row for queued / failed sends.
    pub outbox_id: Option<String>,
    /// Local "sent" mirror id for delivered sends.
    pub email_id: Option<String>,
    /// Readable failure reason; never contains credentials.
    pub error: Option<String>,
}

/* ---------------------------------- drafts ---------------------------------- */

/// `PUT /api/drafts` body.
///
/// The upsert key is `(accountId, draftId)`: the client generates `draftId`
/// once per compose session and sends the same value on every autosave. When
/// omitted the server creates a row and returns the new id in
/// [`SaveDraftResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveDraftInput {
    /// Owning account id.
    pub account_id: String,
    /// Client-generated stable draft identity (upsert key).
    pub draft_id: Option<String>,
    /// The message content, flattened into the same JSON object.
    #[serde(flatten)]
    pub message: OutgoingMessage,
}

/// `PUT /api/drafts` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveDraftResponse {
    /// The persisted draft (with the server-assigned id when it created one).
    pub draft: Draft,
}

/// `GET /api/drafts` query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftListQuery {
    /// Restrict to one account.
    pub account_id: Option<String>,
}

/// `GET /api/drafts` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftListResponse {
    /// Drafts, newest first.
    pub items: Vec<Draft>,
}

/* ---------------------------------- outbox ---------------------------------- */

/// `GET /api/outbox` query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxListQuery {
    /// Restrict to one account.
    pub account_id: Option<String>,
    /// Restrict to one status.
    pub status: Option<OutboxStatus>,
}

/// `GET /api/outbox` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxListResponse {
    /// Outbox rows.
    pub items: Vec<OutboxItem>,
}

/// `POST /api/outbox/:id/retry` and `DELETE /api/outbox/:id` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxActionResponse {
    /// The affected row after the action.
    pub item: OutboxItem,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn wire(value: &impl Serialize) -> Value {
        serde_json::to_value(value).expect("serializes to JSON")
    }

    #[test]
    fn health_and_autodiscover_use_camel_case_and_frozen_enum_spellings() {
        let health = HealthResponse {
            ok: true,
            status: "ok".into(),
            version: "0.1.0".into(),
            db_path: "sqlite".into(),
            has_profile: false,
            account_count: 2,
        };
        assert_eq!(
            wire(&health),
            json!({
                "ok": true,
                "status": "ok",
                "version": "0.1.0",
                "dbPath": "sqlite",
                "hasProfile": false,
                "accountCount": 2
            })
        );
        assert_eq!(
            wire(&AutodiscoverKind::ExchangeOnline),
            json!("exchange-online")
        );
        assert_eq!(
            wire(&AutodiscoverKind::ExchangeOnprem),
            json!("exchange-onprem")
        );
        assert_eq!(wire(&SendStatus::Queued), json!("queued"));
        assert_eq!(wire(&BulkDecision::Dismiss), json!("dismiss"));
    }

    #[test]
    fn create_rule_wire_omits_only_unset_options() {
        let body = json!({
            "name": "收到日期",
            "categoryId": "work",
            "tree": {
                "kind": "field", "field": "date", "op": "on",
                "value": "2026-11-01", "which": "received"
            }
        });
        let mut input: CreateRuleInput = serde_json::from_value(body.clone()).expect("rule input");
        assert_eq!(wire(&input), body);
        input.enabled = Some(false);
        input.order = Some(0);
        let mut explicit = body;
        explicit["enabled"] = json!(false);
        explicit["order"] = json!(0);
        assert_eq!(wire(&input), explicit);
    }

    #[test]
    fn update_rule_wire_sends_only_set_fields() {
        assert_eq!(wire(&UpdateRuleInput::default()), json!({}));
        let toggle = UpdateRuleInput {
            enabled: Some(false),
            ..UpdateRuleInput::default()
        };
        assert_eq!(wire(&toggle), json!({"enabled": false}));
        let mut ordered = toggle;
        ordered.order = Some(0);
        assert_eq!(wire(&ordered), json!({"enabled": false, "order": 0}));
    }

    #[test]
    fn update_task_distinguishes_absent_from_null() {
        let untouched: UpdateTaskInput = serde_json::from_value(json!({})).expect("parses");
        assert_eq!(untouched.due_at, None);

        let cleared: UpdateTaskInput =
            serde_json::from_value(json!({ "dueAt": null })).expect("parses");
        assert_eq!(cleared.due_at, Some(None));

        let set: UpdateTaskInput = serde_json::from_value(json!({
            "dueAt": "2026-11-13T18:00:00+08:00",
            "status": "confirmed"
        }))
        .expect("parses");
        assert_eq!(set.due_at, Some(Some("2026-11-13T18:00:00+08:00".into())));
        assert_eq!(set.status, Some(TaskStatus::Confirmed));

        assert_eq!(wire(&untouched), json!({}));
        assert_eq!(wire(&cleared), json!({ "dueAt": null }));
    }

    #[test]
    fn create_account_input_defaults_label_and_config() {
        // API §4.1/§4.2: label is optional (the store falls back to email) and
        // config defaults to an empty object.
        let minimal: CreateAccountInput = serde_json::from_value(json!({
            "provider": "imap",
            "email": "me@example.com",
            "secret": ""
        }))
        .expect("parses without label/config");
        assert_eq!(minimal.label, "");
        assert!(minimal.config.is_empty());
        assert_eq!(minimal.send, None);

        // The camelCase spellings still bind when the fields are present.
        let full: CreateAccountInput = serde_json::from_value(json!({
            "provider": "imap",
            "label": "工作",
            "email": "me@example.com",
            "config": {"host": "imap.example.com"},
            "secret": "pw",
            "send": {"smtpHost": "smtp.example.com"}
        }))
        .expect("parses");
        assert_eq!(full.label, "工作");
        assert_eq!(
            full.config.get("host").map(String::as_str),
            Some("imap.example.com")
        );
    }

    #[test]
    fn account_view_skips_absent_optional_fields_but_keeps_required_nulls() {
        let view = AccountView {
            id: "a1".into(),
            provider: MailProvider::Ews,
            label: "公司邮箱".into(),
            email: "me@example.com".into(),
            enabled: true,
            has_secret: true,
            last_sync_at: None,
            created_at: "2026-11-12T00:00:00Z".into(),
            send: None,
            has_smtp_password: None,
            signature: None,
            signature_html: None,
            display_name: None,
            sync_state: None,
            retry_at: None,
        };
        let value = wire(&view);
        assert_eq!(value["provider"], json!("ews"));
        assert_eq!(value["hasSecret"], json!(true));
        assert_eq!(value["lastSyncAt"], Value::Null);
        for skipped in ["send", "hasSmtpPassword", "signature", "displayName"] {
            assert!(value.get(skipped).is_none(), "`{skipped}` must be omitted");
        }
    }

    #[test]
    fn send_response_always_carries_the_nullable_fields() {
        let response = SendMessageResponse {
            status: SendStatus::Sent,
            outbox_id: None,
            email_id: Some("e9".into()),
            error: None,
        };
        assert_eq!(
            wire(&response),
            json!({ "status": "sent", "outboxId": null, "emailId": "e9", "error": null })
        );
    }

    #[test]
    fn send_input_carries_the_idempotency_key_when_present() {
        let minimal = json!({
            "accountId": "a1",
            "message": { "bodyText": "hi" }
        });
        let parsed: SendMessageInput = serde_json::from_value(minimal).expect("parses");
        assert_eq!(parsed.idempotency_key, None);
        // §8.1 defaults survive the nested message.
        assert_eq!(parsed.message.mode, crate::domain::ComposeMode::New);
        assert!(parsed.message.include_signature);

        let with_key: SendMessageInput = serde_json::from_value(json!({
            "accountId": "a1",
            "message": { "bodyText": "hi" },
            "idempotencyKey": "k-123"
        }))
        .expect("parses");
        assert_eq!(with_key.idempotency_key.as_deref(), Some("k-123"));
        assert_eq!(wire(&with_key)["idempotencyKey"], json!("k-123"));
    }

    #[test]
    fn account_send_distinguishes_absent_from_explicit_null() {
        let absent: UpdateAccountInput = serde_json::from_value(json!({
            "send": { "smtpHost": "smtp.example.com" }
        }))
        .expect("parses");
        let send = absent.send.expect("send present");
        assert_eq!(send.signature, None);
        assert_eq!(send.display_name, None);

        let cleared: UpdateAccountInput = serde_json::from_value(json!({
            "send": { "signature": null, "displayName": null }
        }))
        .expect("parses");
        let send = cleared.send.expect("send present");
        assert_eq!(send.signature, Some(None));
        assert_eq!(send.display_name, Some(None));
        assert_eq!(
            wire(&send),
            json!({ "signature": null, "displayName": null })
        );

        let set: AccountSendInput = serde_json::from_value(json!({
            "signature": "—— 张三",
            "displayName": "张三"
        }))
        .expect("parses");
        assert_eq!(set.signature, Some(Some("—— 张三".into())));
        assert_eq!(set.display_name, Some(Some("张三".into())));
    }

    #[test]
    fn app_settings_round_trips_with_documented_defaults() {
        let defaults = AppSettings::default();
        assert_eq!(defaults.schema_version, APP_SETTINGS_SCHEMA_VERSION);
        let value = wire(&defaults);
        assert_eq!(
            value,
            json!({
                "schemaVersion": 1,
                "themeId": "default",
                "notificationsEnabled": true,
                "notificationSound": true,
                "remoteContentDefault": "block",
                "htmlComposeDefault": false
            })
        );

        // A stored object missing keys is filled by the defaults, not rejected.
        let sparse: AppSettings = serde_json::from_value(json!({
            "themeId": "solar",
            "remoteContentDefault": "allow"
        }))
        .expect("parses");
        assert_eq!(sparse.theme_id, "solar");
        assert_eq!(sparse.remote_content_default, RemoteContentDefault::Allow);
        assert!(sparse.notifications_enabled);
        assert_eq!(sparse.schema_version, 1);

        let response = SettingsResponse {
            settings: sparse.clone(),
        };
        assert_eq!(wire(&response)["settings"]["themeId"], json!("solar"));

        let patch: UpdateSettingsInput = serde_json::from_value(json!({
            "notificationSound": false
        }))
        .expect("parses");
        assert_eq!(patch.notification_sound, Some(false));
        assert_eq!(patch.theme_id, None);
    }

    #[test]
    fn settings_patch_rejects_schema_version_and_unknown_keys() {
        for body in [json!({ "schemaVersion": 1 }), json!({ "nope": true })] {
            let parsed = serde_json::from_value::<UpdateSettingsInput>(body.clone());
            assert!(parsed.is_err(), "PUT /api/settings must reject {body}");
        }
    }

    #[test]
    fn query_flags_use_the_documented_lenient_parsing() {
        let cases = [
            ("1", Some(true)),
            ("true", Some(true)),
            ("0", Some(false)),
            ("false", Some(false)),
            ("yes", Some(false)),
        ];
        for (raw, expected) in cases {
            let parsed: MessageListQuery =
                serde_json::from_value(json!({ "unreadOnly": raw })).expect("parses");
            assert_eq!(parsed.unread_only, expected, "unreadOnly={raw}");
        }
        let absent: MessageListQuery = serde_json::from_value(json!({})).expect("parses");
        assert_eq!(absent.unread_only, None);

        // §6.1: only the literal "false" turns it off; everything else is true.
        for (raw, expected) in [
            ("false", Some(false)),
            ("0", Some(true)),
            ("no", Some(true)),
            ("TRUE", Some(true)),
        ] {
            let parsed: TaskListQuery =
                serde_json::from_value(json!({ "includeBroadcast": raw })).expect("parses");
            assert_eq!(parsed.include_broadcast, expected, "includeBroadcast={raw}");
        }
        let absent: TaskListQuery = serde_json::from_value(json!({})).expect("parses");
        assert_eq!(absent.include_broadcast, None);
    }

    #[test]
    fn draft_input_is_flattened_into_one_object() {
        let input = SaveDraftInput {
            account_id: "a1".into(),
            draft_id: Some("d1".into()),
            message: OutgoingMessage {
                mode: crate::domain::ComposeMode::New,
                to: vec!["bob@example.com".into()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "hi".into(),
                body_text: "hello".into(),
                body_html: None,
                attachments: Vec::new(),
                include_signature: true,
                reply_to_email_id: None,
                security: None,
            },
        };
        let value = wire(&input);
        for key in ["accountId", "draftId", "mode", "to", "bodyText"] {
            assert!(value.get(key).is_some(), "`{key}` must be top level");
        }
        assert!(value.get("message").is_none(), "message must be flattened");
        assert_eq!(value["bodyHtml"], Value::Null);
    }
}

/// Whether the message is an offline import or belongs to a provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MessageSource {
    LocalEml,
    Provider,
}

/// Result of one multipart EML import entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmlImportItem {
    pub id: String,
    pub folder_id: String,
    pub duplicate: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmlImportResponse {
    pub items: Vec<EmlImportItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmlExportInput {
    pub ids: Vec<String>,
}
