use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyScheme {
    Pgp,
    Smime,
}

impl KeyScheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pgp => "pgp",
            Self::Smime => "smime",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyView {
    pub id: String,
    pub scheme: KeyScheme,
    pub identity: Vec<String>,
    pub fingerprint: String,
    pub label: String,
    pub has_private: bool,
    pub can_sign: bool,
    pub can_encrypt: bool,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecipientKey {
    pub email: String,
    pub key_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OutgoingSecurity {
    pub scheme: KeyScheme,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sign_key_id: Option<String>,
    pub encrypt: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recipient_keys: Vec<RecipientKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailScheme {
    None,
    Pgp,
    Smime,
}

impl From<KeyScheme> for MailScheme {
    fn from(value: KeyScheme) -> Self {
        match value {
            KeyScheme::Pgp => Self::Pgp,
            KeyScheme::Smime => Self::Smime,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Signature {
    Unsigned,
    Valid,
    Invalid,
    UnknownSigner,
    RejectedAlgorithm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Encryption {
    None,
    Locked,
    Decrypted,
    MissingKey,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSecurity {
    pub scheme: MailScheme,
    pub signature: Signature,
    pub encryption: Encryption,
    pub signer_fingerprint: Option<String>,
}

impl Default for MailSecurity {
    fn default() -> Self {
        Self {
            scheme: MailScheme::None,
            signature: Signature::Unsigned,
            encryption: Encryption::None,
            signer_fingerprint: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenSecurityResponse {
    pub security: MailSecurity,
    pub body: Option<crate::domain::MessageBody>,
    pub attachments: Vec<crate::domain::AttachmentMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyList {
    pub items: Vec<KeyView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyResponse {
    pub key: KeyView,
}
