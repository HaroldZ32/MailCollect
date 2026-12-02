//! Server-owned, per-account Graph sessions and encrypted cache files.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mc_mail::account::MailAccount;
use mc_mail::errors::MailError;
use mc_mail::graph::{GraphCacheCipher, GraphOptions, GraphSource, remove_token_cache};
use mc_mail::types::MailSource;
use mc_shared::domain::Account;
use mc_store::crypto::SecretKey;
use uuid::Uuid;

use crate::state::AppState;

#[cfg(test)]
const GRAPH_OPTIONS_SLOT: &str = "accounts.graph-fixture-options";

/// The caller holds the mail lifecycle lock while constructing and registering.
pub(super) fn build_source(
    state: &AppState,
    account: &Account,
    key: Arc<SecretKey>,
) -> Result<Arc<dyn MailSource>, MailError> {
    let mut config = account.config.clone();
    let path = cache_path(&state.data_dir, &account.id)
        .map_err(|_| MailError::not_configured("graph", "账号 ID 无效"))?;
    let path = path.to_str().ok_or_else(|| {
        MailError::not_configured("graph", "用户数据目录路径无法用于 Graph 令牌缓存")
    })?;
    config.insert("cachePath".to_owned(), path.to_owned());
    let account_config = MailAccount::new(
        &account.id,
        mc_mail::types::MailProvider::Graph,
        &account.email,
        config,
        "",
    );
    let mut options = graph_options(state);
    options.cache_cipher = Some(Arc::new(AccountCacheCipher::new(account, key)?));
    let source = Arc::new(GraphSource::with_options(account_config, options)?);
    state
        .services
        .install_graph_source(account.id.clone(), Arc::clone(&source));
    Ok(source)
}

fn graph_options(_state: &AppState) -> GraphOptions {
    #[cfg(test)]
    if let Some(options) = _state.services.service::<GraphOptions>(GRAPH_OPTIONS_SLOT) {
        return (*options).clone();
    }
    GraphOptions::default()
}

/// Remove the session and its credentials while the lifecycle lock is held.
pub(super) fn revoke(state: &AppState, id: &str) -> std::io::Result<()> {
    if let Some(source) = state.services.graph_source(id) {
        source.revoke_credentials()?;
    } else {
        remove_token_cache(&cache_path(&state.data_dir, id)?)?;
    }
    state.services.remove_mail_source(id);
    Ok(())
}

fn cache_path(data_dir: &Path, id: &str) -> std::io::Result<PathBuf> {
    let id = Uuid::parse_str(id).map_err(|_| std::io::ErrorKind::InvalidData)?;
    Ok(data_dir.join("graph-tokens").join(format!("{id}.enc")))
}

struct AccountCacheCipher {
    binding: String,
    key: Arc<SecretKey>,
}

impl AccountCacheCipher {
    fn new(account: &Account, key: Arc<SecretKey>) -> Result<Self, MailError> {
        // JSON preserves boundaries between fields, and the newline separates
        // the binding from the serialized token cache inside the ciphertext.
        let binding = serde_json::to_string(&(
            "graph-cache-v1",
            &account.id,
            &account.email,
            account.enabled,
            &account.config,
        ))
        .map_err(|_| MailError::protocol("无法绑定 Graph 令牌缓存"))?;
        Ok(Self { binding, key })
    }
}

impl GraphCacheCipher for AccountCacheCipher {
    fn seal(&self, credentials: &str) -> Result<String, MailError> {
        self.key
            .encrypt(&format!("{}\n{credentials}", self.binding))
            .map_err(|_| MailError::protocol("无法加密 Graph 令牌缓存"))
    }

    fn open(&self, sealed: &str) -> Option<String> {
        let plaintext = self.key.decrypt(sealed).ok()?;
        let (binding, credentials) = plaintext.split_once('\n')?;
        (binding == self.binding).then(|| credentials.to_owned())
    }
}

#[cfg(test)]
mod tests;
