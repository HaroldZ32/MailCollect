//! OpenAI-compatible HTTP provider implementation.
//!
//! One POST to `<baseUrl>/chat/completions` per attempt. This module is the only
//! place that knows HTTP; it maps every transport/status outcome onto the frozen
//! [`LlmErrorCode`] taxonomy (C3) and scrubs the API key out of every message it
//! produces, so neither an error nor a log line can echo a credential.
//!
//! Why `/chat/completions` and not OpenAI's `/responses` or strict `json_schema`
//! output: DeepSeek, Kimi, Qwen/DashScope, Claude's compatibility layer, Ollama,
//! one-api and LiteLLM all implement chat completions; structured constraints are
//! enforced by this crate on the returned text instead (see `crate::schema`).

use std::fmt;
use std::time::Duration;

use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};

use mc_shared::domain::LlmConfig;

use crate::port::{LlmError, LlmErrorCode, LlmUsage};
use crate::retry::truncate;

/// Timeout used when the config leaves it at zero (reference default: 60s).
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;

/// The `finish_reason` and body length caps applied to echoed details.
const DETAIL_LIMIT: usize = 300;

/// One model call: prompts plus per-call overrides.
#[derive(Debug, Clone, Copy)]
pub struct CompletionOptions<'a> {
    /// System prompt; an empty string omits the system message.
    pub system: &'a str,
    /// User prompt for this attempt.
    pub prompt: &'a str,
    /// Response cap override (`None` = the config's `maxTokens`).
    pub max_tokens: Option<u32>,
    /// Timeout override (`None` = the config's `timeoutMs`).
    pub timeout: Option<Duration>,
}

/// What one gateway call returned.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    /// The assistant text (`""` when the gateway returned no content).
    pub text: String,
    /// Token usage when the gateway reported it.
    pub usage: Option<LlmUsage>,
}

/// Placeholder the hand-written `Debug` impls print instead of a credential.
const REDACTED_API_KEY: &str = "<redacted>";

/// OpenAI-compatible adapter (`/chat/completions`).
///
/// `Debug` is hand-written because the adapter owns the API key: a derived impl
/// would print it, and C4 forbids a credential in a log line or evidence file.
#[derive(Clone)]
pub struct OpenAiCompatible {
    client: Client,
    url: String,
    api_key: Option<String>,
    model: String,
    temperature: f64,
    max_tokens: u32,
    timeout: Duration,
}

impl fmt::Debug for OpenAiCompatible {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiCompatible")
            .field("model", &self.model)
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("timeout", &self.timeout)
            .field("api_key", &self.api_key.as_ref().map(|_| REDACTED_API_KEY))
            .finish()
    }
}

impl OpenAiCompatible {
    /// Builds an adapter; validates the endpoint before any request is made.
    ///
    /// # Errors
    ///
    /// Returns [`LlmErrorCode::BadResponse`] for a blank `baseUrl`/`model` and
    /// [`LlmErrorCode::Network`] when the HTTP client cannot be built.
    pub fn new(config: &LlmConfig, api_key: Option<&str>) -> Result<Self, LlmError> {
        let base_url = config.base_url.trim();
        if base_url.is_empty() {
            return Err(LlmError::new(
                LlmErrorCode::BadResponse,
                "LLM baseUrl 未配置".to_owned(),
                false,
            ));
        }
        let model = config.model.trim();
        if model.is_empty() {
            return Err(LlmError::new(
                LlmErrorCode::BadResponse,
                "LLM model 未配置".to_owned(),
                false,
            ));
        }
        let client = Client::builder().build().map_err(|error| {
            LlmError::new(
                LlmErrorCode::Network,
                scrub_key(&format!("无法创建 HTTP 客户端：{error}"), api_key),
                true,
            )
        })?;
        let timeout_ms = if config.timeout_ms == 0 {
            DEFAULT_TIMEOUT_MS
        } else {
            config.timeout_ms
        };
        Ok(Self {
            client,
            url: format!("{}/chat/completions", base_url.trim_end_matches('/')),
            api_key: api_key.map(str::to_owned).filter(|key| !key.is_empty()),
            model: model.to_owned(),
            temperature: config.temperature,
            max_tokens: config.max_tokens,
            timeout: Duration::from_millis(timeout_ms),
        })
    }

    /// The model this adapter calls.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Performs one completion call and maps every failure onto [`LlmError`].
    ///
    /// # Errors
    ///
    /// Returns a typed [`LlmError`]: status codes map to `auth` (401/403),
    /// `rate_limited` (429), `timeout` (408/504 and client timeouts), `network`
    /// (5xx, connection failures) and `bad_response` for anything else. No error
    /// message ever contains the API key.
    pub async fn complete(&self, options: &CompletionOptions<'_>) -> Result<Completion, LlmError> {
        let timeout = options.timeout.unwrap_or(self.timeout);
        let mut messages = Vec::new();
        if !options.system.is_empty() {
            messages.push(json!({"role": "system", "content": options.system}));
        }
        messages.push(json!({"role": "user", "content": options.prompt}));

        let mut body = serde_json::Map::new();
        body.insert("model".to_owned(), Value::from(self.model.clone()));
        body.insert("messages".to_owned(), Value::Array(messages));
        body.insert("temperature".to_owned(), json!(self.temperature));
        body.insert("stream".to_owned(), Value::Bool(false));
        let max_tokens = options.max_tokens.unwrap_or(self.max_tokens);
        if max_tokens > 0 {
            body.insert("max_tokens".to_owned(), Value::from(max_tokens));
        }

        let mut request = self
            .client
            .post(&self.url)
            .timeout(timeout)
            .json(&Value::Object(body));
        if let Some(key) = self.api_key.as_deref() {
            request = request.bearer_auth(key);
        }

        let response = request
            .send()
            .await
            .map_err(|error| self.transport_error(&error, timeout))?;
        let status = response.status().as_u16();
        let payload = response
            .text()
            .await
            .map_err(|error| self.transport_error(&error, timeout))?;
        if !(200..300).contains(&status) {
            return Err(self.status_error(status, &payload));
        }
        self.parse_completion(&payload)
    }

    fn parse_completion(&self, payload: &str) -> Result<Completion, LlmError> {
        let envelope: ChatEnvelope = serde_json::from_str(payload).map_err(|error| {
            LlmError::new(
                LlmErrorCode::BadResponse,
                self.scrub(&format!(
                    "网关响应不是合法的 chat completions JSON：{error}"
                )),
                false,
            )
        })?;
        let Some(choice) = envelope.choices.into_iter().next() else {
            return Err(LlmError::new(
                LlmErrorCode::BadResponse,
                "网关响应缺少 choices".to_owned(),
                false,
            ));
        };
        Ok(Completion {
            text: choice.message.content.unwrap_or_default(),
            usage: envelope.usage.map(|usage| LlmUsage {
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
            }),
        })
    }

    fn status_error(&self, status: u16, body: &str) -> LlmError {
        let detail = self.scrub(&truncate(body.trim(), DETAIL_LIMIT));
        match status {
            401 | 403 => LlmError::new(
                LlmErrorCode::Auth,
                format!("鉴权失败（HTTP {status}）：{detail}"),
                false,
            ),
            429 => LlmError::new(
                LlmErrorCode::RateLimited,
                "触发限流（HTTP 429）".to_owned(),
                true,
            ),
            408 | 504 => LlmError::new(
                LlmErrorCode::Timeout,
                format!("网关超时（HTTP {status}）"),
                true,
            ),
            500..=599 => LlmError::new(
                LlmErrorCode::Network,
                format!("上游错误（HTTP {status}）：{detail}"),
                true,
            ),
            _ => LlmError::new(
                LlmErrorCode::BadResponse,
                format!("请求被拒绝（HTTP {status}）：{detail}"),
                false,
            ),
        }
    }

    fn transport_error(&self, error: &reqwest::Error, timeout: Duration) -> LlmError {
        if error.is_timeout() {
            return LlmError::new(
                LlmErrorCode::Timeout,
                format!("请求超时（{}ms）", timeout.as_millis()),
                true,
            );
        }
        let detail = self.scrub(&truncate(&error.to_string(), DETAIL_LIMIT));
        LlmError::new(
            LlmErrorCode::Network,
            format!("网络请求失败：{detail}"),
            true,
        )
    }

    fn scrub(&self, text: &str) -> String {
        scrub_key(text, self.api_key.as_deref())
    }
}

fn scrub_key(text: &str, api_key: Option<&str>) -> String {
    match api_key {
        Some(key) if !key.is_empty() => text.replace(key, "***"),
        _ => text.to_owned(),
    }
}

#[derive(Debug, Deserialize)]
struct ChatEnvelope {
    #[serde(default)]
    choices: Vec<ChatChoice>,
    #[serde(default)]
    usage: Option<ChatUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

/// Local fake gateways used by the unit tests of this crate.
///
/// A real HTTP server on an ephemeral localhost port: the tests exercise the
/// actual `reqwest` request/response path (headers, status codes, bodies) without
/// touching the network or spending tokens.
#[cfg(test)]
pub(crate) mod test_gateway {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// A running fake gateway.
    pub struct FakeGateway {
        /// Base URL to hand to [`super::OpenAiCompatible`].
        pub base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl FakeGateway {
        /// Number of requests received so far.
        pub fn request_count(&self) -> usize {
            self.requests.lock().expect("requests").len()
        }

        /// The `index`-th request, headers and body, as received.
        pub fn request(&self, index: usize) -> String {
            self.requests.lock().expect("requests")[index].clone()
        }
    }

    /// Starts a gateway answering `respond(request_index, request_body)`.
    pub async fn spawn<F>(respond: F) -> FakeGateway
    where
        F: Fn(usize, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake gateway");
        let address = listener.local_addr().expect("fake gateway address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        tokio::spawn(async move {
            let mut index = 0usize;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let request = read_request(&mut socket).await;
                let body = request
                    .split_once("\r\n\r\n")
                    .map(|(_, body)| body.to_owned())
                    .unwrap_or_default();
                let (status, payload) = respond(index, &body);
                recorded.lock().expect("requests").push(request);
                index += 1;
                let response = format!(
                    "HTTP/1.1 {status} FAKE\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        FakeGateway {
            base_url: format!("http://{address}/v1"),
            requests,
        }
    }

    /// A well-formed chat-completions body carrying `content`.
    pub fn chat_completion(content: &str) -> String {
        serde_json::json!({
            "id": "chatcmpl-fake",
            "object": "chat.completion",
            "model": "fake-model",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18 }
        })
        .to_string()
    }

    async fn read_request(socket: &mut TcpStream) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let read = socket.read(&mut chunk).await.unwrap_or_default();
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&buffer).into_owned();
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .filter_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("content-length") {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .next()
                    .unwrap_or(0);
                if buffer.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buffer).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::test_gateway::{chat_completion, spawn};
    use super::*;
    use mc_shared::domain::LlmProtocol;

    fn config_for(base_url: &str) -> LlmConfig {
        LlmConfig {
            id: "cfg-1".to_owned(),
            label: "fake".to_owned(),
            protocol: LlmProtocol::OpenaiCompatible,
            base_url: base_url.to_owned(),
            model: "fake-model".to_owned(),
            api_key_ref: None,
            temperature: 0.2,
            max_tokens: 64,
            timeout_ms: 5_000,
            is_default: true,
        }
    }

    fn options(prompt: &str) -> CompletionOptions<'_> {
        CompletionOptions {
            system: "你是邮件助手",
            prompt,
            max_tokens: None,
            timeout: None,
        }
    }

    #[tokio::test]
    async fn a_call_returns_text_usage_and_sends_the_frozen_body() {
        let gateway = spawn(|_index, _body| (200, chat_completion("hello"))).await;
        let adapter = OpenAiCompatible::new(&config_for(&gateway.base_url), Some("sk-test"))
            .expect("adapter");

        let completion = adapter.complete(&options("hi")).await.expect("complete");
        assert_eq!(completion.text, "hello");
        assert_eq!(
            completion.usage,
            Some(LlmUsage {
                prompt_tokens: 11,
                completion_tokens: 7
            })
        );

        let request = gateway.request(0);
        assert!(
            request.starts_with("POST /v1/chat/completions"),
            "unexpected request line: {request}"
        );
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-test")
        );
        let body: Value =
            serde_json::from_str(request.split_once("\r\n\r\n").expect("request body").1)
                .expect("json body");
        assert_eq!(body["model"], "fake-model");
        assert_eq!(body["stream"], false);
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["max_tokens"], 64);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "你是邮件助手");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"], "hi");
    }

    #[tokio::test]
    async fn an_absent_key_sends_no_authorization_header() {
        let gateway = spawn(|_index, _body| (200, chat_completion("ok"))).await;
        let adapter = OpenAiCompatible::new(&config_for(&gateway.base_url), None).expect("adapter");
        adapter.complete(&options("hi")).await.expect("complete");

        let request = gateway.request(0).to_ascii_lowercase();
        assert!(!request.contains("authorization:"));
    }

    #[tokio::test]
    async fn statuses_map_onto_the_frozen_error_codes() {
        let cases = [
            (401, LlmErrorCode::Auth, false),
            (403, LlmErrorCode::Auth, false),
            (429, LlmErrorCode::RateLimited, true),
            (408, LlmErrorCode::Timeout, true),
            (504, LlmErrorCode::Timeout, true),
            (500, LlmErrorCode::Network, true),
            (503, LlmErrorCode::Network, true),
            (400, LlmErrorCode::BadResponse, false),
        ];
        for (status, code, retryable) in cases {
            let gateway = spawn(move |_index, _body| (status, "{}".to_owned())).await;
            let adapter =
                OpenAiCompatible::new(&config_for(&gateway.base_url), None).expect("adapter");
            let error = adapter
                .complete(&options("hi"))
                .await
                .expect_err("status error");
            assert_eq!(error.code, code, "HTTP {status}");
            assert_eq!(error.retryable, retryable, "HTTP {status}");
        }
    }

    #[tokio::test]
    async fn the_api_key_is_scrubbed_from_errors() {
        let gateway = spawn(|_index, _body| (500, "rejected key sk-live-123".to_owned())).await;
        let adapter = OpenAiCompatible::new(&config_for(&gateway.base_url), Some("sk-live-123"))
            .expect("adapter");
        let error = adapter
            .complete(&options("hi"))
            .await
            .expect_err("upstream error");
        assert!(error.message.contains("***"), "{}", error.message);
        assert!(!error.message.contains("sk-live-123"));
    }

    #[test]
    fn an_incomplete_config_is_rejected_before_any_request() {
        let mut blank_url = config_for("http://127.0.0.1:1/v1");
        blank_url.base_url = "   ".to_owned();
        let error = OpenAiCompatible::new(&blank_url, None).expect_err("blank base url");
        assert_eq!(error.code, LlmErrorCode::BadResponse);
        assert!(!error.retryable);

        let mut blank_model = config_for("http://127.0.0.1:1/v1");
        blank_model.model = "  ".to_owned();
        let error = OpenAiCompatible::new(&blank_model, None).expect_err("blank model");
        assert_eq!(error.code, LlmErrorCode::BadResponse);
    }

    #[test]
    fn debug_output_masks_the_api_key() {
        let adapter = OpenAiCompatible::new(
            &config_for("http://127.0.0.1:1/v1"),
            Some("sk-debug-canary"),
        )
        .expect("adapter");
        let rendered = format!("{adapter:?}");
        assert!(!rendered.contains("sk-debug-canary"), "{rendered}");
        assert!(!rendered.contains("sk-debug"), "no prefix leak: {rendered}");
        assert!(
            !rendered.contains("c2stZGVidWctY2FuYXJ5"),
            "no base64 form: {rendered}"
        );
        assert!(rendered.contains(REDACTED_API_KEY), "{rendered}");

        let keyless =
            OpenAiCompatible::new(&config_for("http://127.0.0.1:1/v1"), None).expect("adapter");
        let rendered = format!("{keyless:?}");
        assert!(rendered.contains("api_key: None"), "{rendered}");
    }

    #[tokio::test]
    async fn a_connection_failure_is_a_retryable_network_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        drop(listener);

        let adapter = OpenAiCompatible::new(&config_for(&format!("http://{address}/v1")), None)
            .expect("adapter");
        let error = adapter
            .complete(&options("hi"))
            .await
            .expect_err("connection refused");
        assert_eq!(error.code, LlmErrorCode::Network);
        assert!(error.retryable);
    }

    #[tokio::test]
    async fn empty_content_is_data_and_a_choice_less_body_is_a_bad_response() {
        let gateway = spawn(|index, _body| match index {
            0 => (200, chat_completion("")),
            _ => (200, r#"{"choices":[]}"#.to_owned()),
        })
        .await;
        let adapter = OpenAiCompatible::new(&config_for(&gateway.base_url), None).expect("adapter");

        let completion = adapter
            .complete(&options("hi"))
            .await
            .expect("empty text is data");
        assert_eq!(completion.text, "");

        let error = adapter
            .complete(&options("hi"))
            .await
            .expect_err("missing choices");
        assert_eq!(error.code, LlmErrorCode::BadResponse);
    }

    #[tokio::test]
    async fn a_per_call_timeout_and_token_cap_override_the_config() {
        let gateway = spawn(|_index, _body| (200, chat_completion("ok"))).await;
        let adapter = OpenAiCompatible::new(&config_for(&gateway.base_url), None).expect("adapter");
        adapter
            .complete(&CompletionOptions {
                system: "",
                prompt: "hi",
                max_tokens: Some(8),
                timeout: Some(Duration::from_millis(2_000)),
            })
            .await
            .expect("complete");

        let request = gateway.request(0);
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").expect("body").1)
            .expect("json body");
        assert_eq!(body["max_tokens"], 8);
        assert_eq!(
            body["messages"].as_array().expect("messages").len(),
            1,
            "an empty system prompt is omitted"
        );
    }
}
