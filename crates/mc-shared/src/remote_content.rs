//! M2 remote image policy, resource descriptors and destination syntax.

use serde::{Deserialize, Serialize};
use url::Url;

use crate::api::RemoteContentDefault;

pub const CHANGE_EVENT: &str = "remote-content-changed";
pub const MAX_RESOURCES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Message,
    Site,
    Sender,
}

impl Scope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Site => "site",
            Self::Sender => "sender",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExceptionInput {
    pub scope: Scope,
    pub account_id: String,
    pub key: String,
    pub action: RemoteContentDefault,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteException {
    pub id: String,
    #[serde(flatten)]
    pub policy: ExceptionInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub default: RemoteContentDefault,
    pub exceptions: Vec<RemoteException>,
    pub revision: String,
}

impl Policy {
    pub fn permits(&self, account: &str, message: &str, sender: &str, origin: &str) -> bool {
        let sender = sender.trim().to_ascii_lowercase();
        for (scope, key) in [
            (Scope::Message, message),
            (Scope::Site, origin),
            (Scope::Sender, sender.as_str()),
        ] {
            if let Some(exception) = self.exceptions.iter().find(|record| {
                let policy = &record.policy;
                policy.scope == scope && policy.account_id == account && policy.key == key
            }) {
                return exception.policy.action == RemoteContentDefault::Allow;
            }
        }
        self.default == RemoteContentDefault::Allow
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedException {
    pub exception: RemoteException,
    pub revision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemovedException {
    pub ok: bool,
    pub revision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub id: String,
    pub origin: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub html: Option<String>,
    pub resources: Vec<Resource>,
    pub blocked_origins: Vec<String>,
    pub revision: String,
}

pub fn http_url(raw: &str) -> Option<Url> {
    if raw.len() > 4096 || raw.contains(['\r', '\n', '\t', '\\']) {
        return None;
    }
    let (_, tail) = raw.split_once("://")?;
    let authority = tail.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let mut url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

pub fn origin_key(raw: &str) -> Option<String> {
    let url = http_url(raw)?;
    if url.path() != "/" || url.query().is_some() {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

pub fn sender_key(raw: &str) -> Option<String> {
    let mail = raw.trim();
    let (user, domain) = mail.split_once('@')?;
    if user.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || mail.len() > 320
        || mail
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '<' | '>'))
    {
        return None;
    }
    Some(mail.to_ascii_lowercase())
}
