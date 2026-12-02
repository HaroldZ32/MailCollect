//! Validated provider endpoints shared by configuration and HTTP transport.

use reqwest::Url;

/// URL errors deliberately carry no input text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProviderUrlError {
    #[error("baseUrl 必须是有效的 HTTP 或 HTTPS 地址")]
    Invalid,
    #[error("baseUrl 不得包含用户名或密码，请使用单独的 API Key 字段")]
    UserInfo,
}

/// Parses an absolute HTTP(S) provider URL with no embedded credentials.
pub fn parse_provider_url(input: &str) -> Result<Url, ProviderUrlError> {
    let input = input.trim();
    let (_, rest) = input.split_once("://").ok_or(ProviderUrlError::Invalid)?;
    let authority = rest
        .split(['/', '\\', '?', '#'])
        .next()
        .filter(|part| !part.is_empty())
        .ok_or(ProviderUrlError::Invalid)?;
    let url = Url::parse(input).map_err(|_| ProviderUrlError::Invalid)?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err(ProviderUrlError::Invalid);
    }
    // The parser normalizes empty userinfo away. Reject its syntax too.
    if authority.contains('@') || !url.username().is_empty() || url.password().is_some() {
        return Err(ProviderUrlError::UserInfo);
    }
    Ok(url)
}
