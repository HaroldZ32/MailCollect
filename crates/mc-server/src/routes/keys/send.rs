use std::collections::{BTreeMap, BTreeSet};

use mc_mail::{
    dispatch::MimeProtection,
    security::{self, Protect},
};
use mc_shared::{
    domain::{Account, OutgoingMessage},
    security::RecipientKey,
};
use mc_store::repos::keys;

use super::{conflict, ready};
use crate::{error::ApiError, state::AppState};

/// Freeze the actual per-recipient selections before writing a queued snapshot.
pub(crate) fn resolve(
    state: &AppState,
    account: &Account,
    message: &mut OutgoingMessage,
) -> Result<Option<MimeProtection>, ApiError> {
    let Some(selection) = message.security.as_mut() else {
        return Ok(None);
    };
    let scheme = selection.scheme;
    if !selection.encrypt
        && (selection.sign_key_id.is_none() || !selection.recipient_keys.is_empty())
    {
        return Err(conflict("请选择有效的签名或收件人加密设置"));
    }
    let mut all = state.db.read(|conn| keys::list(conn, scheme))?;
    let mut chosen = BTreeMap::new();
    for selected in &selection.recipient_keys {
        let address =
            security::email(&selected.email).ok_or_else(|| conflict("收件人邮箱不合法"))?;
        if chosen.insert(address, selected.key_id.as_str()).is_some() {
            return Err(conflict("同一收件人只能选择一份密钥"));
        }
    }
    let mut recipients = Vec::new();
    let mut resolved = Vec::new();
    if selection.encrypt {
        let unique = message
            .to
            .iter()
            .chain(&message.cc)
            .chain(&message.bcc)
            .map(|address| security::email(address).ok_or_else(|| conflict("收件人邮箱不合法")))
            .collect::<Result<BTreeSet<_>, _>>()?;
        for email in unique {
            let explicit = chosen.remove(&email);
            let mut keys = all.iter().filter(|key| {
                key.view.can_encrypt
                    && key.view.identity.contains(&email)
                    && explicit.is_none_or(|id| id == key.view.id)
            });
            let key = keys
                .next()
                .ok_or_else(|| conflict("某个收件人没有可用的加密密钥"))?;
            if keys.next().is_some() {
                return Err(conflict("某个收件人有多份密钥，请明确选择"));
            }
            recipients.push(key.public.clone());
            resolved.push(RecipientKey {
                email,
                key_id: key.view.id.clone(),
            });
        }
        if !chosen.is_empty() || recipients.is_empty() {
            return Err(conflict("密钥选择与收件人不匹配"));
        }
    }
    selection.recipient_keys = resolved;
    let signer = if let Some(id) = selection.sign_key_id.as_deref() {
        let index = all
            .iter()
            .position(|key| {
                key.view.id == id
                    && key.view.has_private
                    && key.view.can_sign
                    && security::email(&account.email)
                        .is_some_and(|email| key.view.identity.contains(&email))
            })
            .ok_or_else(|| conflict("签名密钥必须属于发件账号并可签名"))?;
        Some(ready(state, all.swap_remove(index))?)
    } else {
        None
    };
    Ok(Some(Box::new(move |mime| {
        security::protect(
            &mime,
            &Protect {
                scheme,
                signer: signer.as_ref().map(|key| key.material()),
                recipients: &recipients,
            },
        )
    })))
}
