//! Provider-neutral LLM port: requests, responses and errors.
//!
//! [`LlmPort`] is the single structured entry every AI feature goes through
//! (C3): extraction items, broadcast verdicts and semantic-rule leaves all call
//! [`LlmPort::structured`] and never an HTTP client directly. The port
//!
//! * validates the model's text against a [`JsonSchema`] (it never trusts the
//!   model),
//! * treats an EMPTY body as a retryable `blank_response` (the DeepSeek JSON-mode
//!   quirk) instead of conflating it with "no tasks",
//! * repairs at most twice by re-sending the request with
//!   [`REPAIR_INSTRUCTION`](mc_shared::extraction::REPAIR_INSTRUCTION) and the
//!   failed output appended,
//! * never retries transport errors (re-sending has no repair value),
//! * returns [`LlmResult`] only for a validated value; a failure is a typed
//!   [`LlmError`], never a half-valid object.

use std::fmt;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use mc_shared::api::LlmTestResponse;
use mc_shared::domain::{LlmConfig, LlmProtocol};

use crate::openai_compat::{CompletionOptions, OpenAiCompatible};
use crate::retry;
use crate::schema::{self, JsonSchema};

/// Longest timeout a [`LlmPort::ping`] may use.
const PING_TIMEOUT_MS: u64 = 15_000;

/// Error taxonomy of the port, frozen by C3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LlmErrorCode {
    /// 401/403: the credential is missing, wrong or expired.
    Auth,
    /// 429: the provider asked us to slow down.
    RateLimited,
    /// 408/504 or a client-side deadline.
    Timeout,
    /// 5xx or a connection failure.
    Network,
    /// The model returned an empty body (`finish_reason=stop`, no content).
    BlankResponse,
    /// The gateway answered, but not with a usable chat-completions payload.
    BadResponse,
    /// The text parsed as JSON but did not satisfy the caller's schema.
    SchemaViolation,
}

impl LlmErrorCode {
    /// The wire spelling used in logs, details and tests.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::RateLimited => "rate_limited",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::BlankResponse => "blank_response",
            Self::BadResponse => "bad_response",
            Self::SchemaViolation => "schema_violation",
        }
    }
}

/// A typed LLM failure. Provider operations generate diagnostic messages
/// locally from the failure class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmError {
    /// Frozen error taxonomy value.
    pub code: LlmErrorCode,
    /// Readable, redacted explanation.
    pub message: String,
    /// Whether a later attempt could plausibly succeed.
    pub retryable: bool,
}

impl LlmError {
    /// Builds a typed failure.
    #[must_use]
    pub fn new(code: LlmErrorCode, message: String, retryable: bool) -> Self {
        Self {
            code,
            message,
            retryable,
        }
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for LlmError {}

/// One structured call: system prompt, user prompt and repair budget.
#[derive(Debug, Clone, Copy)]
pub struct StructuredRequest<'a> {
    /// System prompt (role instruction).
    pub system: &'a str,
    /// User prompt for the first attempt.
    pub user: &'a str,
    /// Extra repair attempts after the first failure; `None` = the contract
    /// default of two.
    pub max_repairs: Option<u32>,
}

/// Token usage of a call (summed across repair attempts).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LlmUsage {
    /// Prompt tokens the gateway reported.
    pub prompt_tokens: u64,
    /// Completion tokens the gateway reported.
    pub completion_tokens: u64,
}

/// A validated structured answer.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmResult<T> {
    /// The validated, decoded value.
    pub value: T,
    /// The raw text of the last attempt (kept for debugging).
    pub raw: String,
    /// Token usage summed over every attempt.
    pub usage: Option<LlmUsage>,
    /// Whether a repair attempt produced the answer.
    pub repaired: bool,
    /// Total wall-clock latency in milliseconds.
    pub latency_ms: u64,
}

/// The single seam every LLM call goes through.
///
/// `Debug` is hand-written: the type owns an adapter that holds the API key, so
/// a derived impl would print the credential (C4). The rendering masks it via
/// the adapter's own `Debug`.
#[derive(Clone)]
pub struct LlmPort {
    config: LlmConfig,
    adapter: OpenAiCompatible,
}

impl fmt::Debug for LlmPort {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LlmPort")
            .field("protocol", &self.config.protocol)
            .field("model", &self.adapter.model())
            .field("adapter", &self.adapter)
            .finish()
    }
}

impl LlmPort {
    /// Builds a port for one persisted configuration.
    ///
    /// # Errors
    ///
    /// Returns [`LlmErrorCode::BadResponse`] for the native
    /// `anthropic-messages` protocol (not implemented: use Claude's
    /// OpenAI-compatible layer) or a blank base URL/model, and
    /// [`LlmErrorCode::Network`] when the HTTP client cannot be built.
    pub fn new(config: LlmConfig, api_key: Option<&str>) -> Result<Self, LlmError> {
        if config.protocol == LlmProtocol::AnthropicMessages {
            return Err(LlmError::new(
                LlmErrorCode::BadResponse,
                "anthropic-messages 原生协议尚未实现；请选择「Claude（OpenAI 兼容层）」并把 baseURL 指向兼容端点"
                    .to_owned(),
                false,
            ));
        }
        let adapter = OpenAiCompatible::new(&config, api_key)?;
        Ok(Self { config, adapter })
    }

    /// The configuration this port was built from.
    #[must_use]
    pub fn config(&self) -> &LlmConfig {
        &self.config
    }

    /// The model name (part of the semantic cache key).
    #[must_use]
    pub fn model(&self) -> &str {
        self.adapter.model()
    }

    /// Runs one structured call: validate, decode, and repair on failure.
    ///
    /// # Errors
    ///
    /// Returns the last [`LlmError`] when every attempt failed. Transport
    /// failures abort immediately; only `blank_response` and
    /// `schema_violation` consume the repair budget.
    pub async fn structured<T: DeserializeOwned>(
        &self,
        schema: &JsonSchema,
        request: &StructuredRequest<'_>,
    ) -> Result<LlmResult<T>, LlmError> {
        let total_attempts = retry::attempts(request.max_repairs);
        let started = Instant::now();
        let mut prompt = request.user.to_owned();
        let mut usage: Option<LlmUsage> = None;
        let mut raw: String;
        let mut last_error: Option<LlmError> = None;

        for attempt in 0..total_attempts {
            let completion = self
                .adapter
                .complete(&CompletionOptions {
                    system: request.system,
                    prompt: &prompt,
                    max_tokens: None,
                    timeout: None,
                })
                .await?;
            merge_usage(&mut usage, completion.usage);
            raw = completion.text;

            if raw.trim().is_empty() {
                last_error = Some(LlmError::new(
                    LlmErrorCode::BlankResponse,
                    format!(
                        "模型返回空白响应（第 {}/{total_attempts} 次尝试）",
                        attempt + 1
                    ),
                    true,
                ));
            } else {
                match schema::decode_checked::<T>(schema, &raw) {
                    Ok(value) => {
                        return Ok(LlmResult {
                            value,
                            raw,
                            usage,
                            repaired: attempt > 0,
                            latency_ms: elapsed_ms(started),
                        });
                    }
                    Err(_) => {
                        last_error = Some(LlmError::new(
                            LlmErrorCode::SchemaViolation,
                            "模型输出不符合要求的 JSON 结构".to_owned(),
                            true,
                        ));
                    }
                }
            }

            if attempt + 1 < total_attempts
                && let Some(error) = last_error.as_ref()
            {
                prompt = retry::build_repair_prompt(request.user, &raw, error.code, &error.message);
            }
        }

        Err(last_error.unwrap_or_else(|| {
            LlmError::new(
                LlmErrorCode::BadResponse,
                "结构化调用失败（无具体错误）".to_owned(),
                false,
            )
        }))
    }

    /// Round-trips a tiny prompt so the settings UI can test a provider.
    ///
    /// Failures are returned as data (`ok:false`) — a bad provider is not an
    /// API error (API_CONTRACT §4.4).
    pub async fn ping(&self) -> LlmTestResponse {
        let started = Instant::now();
        let timeout_ms = self.config.timeout_ms;
        let ping_timeout = if timeout_ms == 0 {
            PING_TIMEOUT_MS
        } else {
            timeout_ms.min(PING_TIMEOUT_MS)
        };
        let result = self
            .adapter
            .complete(&CompletionOptions {
                system: "",
                prompt: "只回复 OK",
                max_tokens: Some(8),
                timeout: Some(Duration::from_millis(ping_timeout)),
            })
            .await;
        let latency_ms = elapsed_ms(started);
        match result {
            Ok(_) => LlmTestResponse {
                ok: true,
                latency_ms,
                detail: "模型连通性测试成功".to_owned(),
            },
            Err(error) => LlmTestResponse {
                ok: false,
                latency_ms,
                detail: format!("[{}] {}", error.code.as_str(), error.message),
            },
        }
    }
}

fn merge_usage(total: &mut Option<LlmUsage>, next: Option<LlmUsage>) {
    let Some(next) = next else {
        return;
    };
    match total {
        Some(total) => {
            total.prompt_tokens += next.prompt_tokens;
            total.completion_tokens += next.completion_tokens;
        }
        None => *total = Some(next),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai_compat::test_gateway::{chat_completion, spawn};
    use mc_shared::extraction::REPAIR_INSTRUCTION;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Answer {
        #[serde(rename = "match")]
        is_match: bool,
    }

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

    fn port_for(base_url: &str) -> LlmPort {
        LlmPort::new(config_for(base_url), Some("sk-test")).expect("port")
    }

    fn answer_schema() -> JsonSchema {
        JsonSchema::parse(
            r#"{
                "type": "object",
                "required": ["match"],
                "additionalProperties": false,
                "properties": { "match": { "type": "boolean" } }
            }"#,
        )
        .expect("answer schema")
    }

    fn request(user: &str) -> StructuredRequest<'_> {
        StructuredRequest {
            system: "你是邮件助手",
            user,
            max_repairs: None,
        }
    }

    #[tokio::test]
    async fn a_valid_answer_is_returned_with_usage_and_latency() {
        let gateway = spawn(|_index, _body| (200, chat_completion(r#"{"match":true}"#))).await;
        let result = port_for(&gateway.base_url)
            .structured::<Answer>(&answer_schema(), &request("判断"))
            .await
            .expect("structured");

        assert!(result.value.is_match);
        assert!(!result.repaired);
        assert_eq!(result.raw, r#"{"match":true}"#);
        assert_eq!(
            result.usage,
            Some(LlmUsage {
                prompt_tokens: 11,
                completion_tokens: 7
            })
        );
        assert_eq!(gateway.request_count(), 1);
    }

    #[tokio::test]
    async fn a_blank_response_is_repaired_and_flagged() {
        let gateway = spawn(|index, _body| match index {
            0 => (200, chat_completion("   ")),
            _ => (200, chat_completion(r#"{"match":false}"#)),
        })
        .await;
        let result = port_for(&gateway.base_url)
            .structured::<Answer>(&answer_schema(), &request("判断"))
            .await
            .expect("repaired");

        assert!(!result.value.is_match);
        assert!(result.repaired);
        assert_eq!(gateway.request_count(), 2);
        let second = gateway.request(1);
        assert!(
            second.contains(REPAIR_INSTRUCTION),
            "the frozen repair instruction is appended"
        );
        assert!(second.contains("blank_response"));
        assert!(
            result.usage
                == Some(LlmUsage {
                    prompt_tokens: 22,
                    completion_tokens: 14
                }),
            "usage is summed over both attempts"
        );
    }

    #[tokio::test]
    async fn a_blank_response_without_a_repair_budget_is_an_error() {
        let gateway = spawn(|_index, _body| (200, chat_completion(""))).await;
        let error = port_for(&gateway.base_url)
            .structured::<Answer>(
                &answer_schema(),
                &StructuredRequest {
                    system: "",
                    user: "判断",
                    max_repairs: Some(0),
                },
            )
            .await
            .expect_err("blank");

        assert_eq!(error.code, LlmErrorCode::BlankResponse);
        assert!(error.retryable);
        assert_eq!(gateway.request_count(), 1);
    }

    #[tokio::test]
    async fn a_schema_violation_triggers_the_repair_prompt() {
        let gateway = spawn(|index, _body| match index {
            0 => (200, chat_completion(r#"{"match":"yes"}"#)),
            _ => (200, chat_completion(r#"{"match":true}"#)),
        })
        .await;
        let result = port_for(&gateway.base_url)
            .structured::<Answer>(&answer_schema(), &request("判断"))
            .await
            .expect("repaired");

        assert!(result.value.is_match);
        assert!(result.repaired);
        assert_eq!(gateway.request_count(), 2);
        assert!(gateway.request(1).contains("schema_violation"));
    }

    #[tokio::test]
    async fn structured_decode_failures_use_a_static_reason() {
        let gateway = spawn(|_, _| (200, chat_completion(r#"{"match":"synthetic-answer"}"#))).await;
        let schema =
            JsonSchema::from_value(serde_json::Value::Bool(true)).expect("permissive schema");
        let error = port_for(&gateway.base_url)
            .structured::<Answer>(
                &schema,
                &StructuredRequest {
                    max_repairs: Some(0),
                    ..request("判断")
                },
            )
            .await
            .expect_err("the response cannot decode into Answer");
        assert_eq!(error.code, LlmErrorCode::SchemaViolation);
        assert!(error.retryable);
        assert!(!error.message.contains("synthetic-answer"));
        assert_eq!(error.message, "模型输出不符合要求的 JSON 结构");
    }

    #[tokio::test]
    async fn the_repair_budget_is_one_call_plus_two_repairs_by_default() {
        let gateway = spawn(|_index, _body| (200, chat_completion(r#"{"match":"maybe"}"#))).await;
        let error = port_for(&gateway.base_url)
            .structured::<Answer>(&answer_schema(), &request("判断"))
            .await
            .expect_err("exhausted");

        assert_eq!(error.code, LlmErrorCode::SchemaViolation);
        assert!(error.retryable);
        assert_eq!(gateway.request_count(), 3, "one call plus two repairs");
    }

    #[tokio::test]
    async fn transport_errors_abort_without_consuming_the_repair_budget() {
        let gateway = spawn(|_index, _body| (401, "unauthorized".to_owned())).await;
        let error = port_for(&gateway.base_url)
            .structured::<Answer>(&answer_schema(), &request("判断"))
            .await
            .expect_err("auth");

        assert_eq!(error.code, LlmErrorCode::Auth);
        assert!(!error.retryable);
        assert_eq!(gateway.request_count(), 1);
    }

    #[tokio::test]
    async fn fenced_json_is_accepted() {
        let gateway =
            spawn(|_index, _body| (200, chat_completion("```json\n{\"match\":true}\n```"))).await;
        let result = port_for(&gateway.base_url)
            .structured::<Answer>(&answer_schema(), &request("判断"))
            .await
            .expect("fenced");
        assert!(result.value.is_match);
        assert!(!result.repaired);
    }

    #[tokio::test]
    async fn a_non_json_answer_is_a_repair_worthy_schema_violation() {
        let gateway = spawn(|index, _body| match index {
            0 => (200, chat_completion("我不能回答这个问题")),
            _ => (200, chat_completion(r#"{"match":false}"#)),
        })
        .await;
        let result = port_for(&gateway.base_url)
            .structured::<Answer>(&answer_schema(), &request("判断"))
            .await
            .expect("repaired");
        assert!(!result.value.is_match);
        assert!(result.repaired);
        assert!(gateway.request(1).contains("上一次输出"));
    }

    #[tokio::test]
    async fn ping_reports_success_and_failure_as_data() {
        let gateway = spawn(|index, _body| match index {
            0 => (200, chat_completion("OK")),
            _ => (401, "{}".to_owned()),
        })
        .await;
        let port = port_for(&gateway.base_url);

        let ok = port.ping().await;
        assert!(ok.ok, "{}", ok.detail);
        assert_eq!(ok.detail, "模型连通性测试成功");
        assert!(ok.latency_ms < 5_000);

        let failed = port.ping().await;
        assert!(!failed.ok);
        assert!(failed.detail.starts_with("[auth]"), "{}", failed.detail);
    }

    #[test]
    fn the_native_anthropic_protocol_is_refused_explicitly() {
        let mut config = config_for("https://api.anthropic.com/v1");
        config.protocol = LlmProtocol::AnthropicMessages;
        let error = LlmPort::new(config, None).expect_err("not implemented");
        assert_eq!(error.code, LlmErrorCode::BadResponse);
        assert!(!error.retryable);
        assert!(error.message.contains("anthropic-messages"));
    }

    #[test]
    fn debug_output_never_echoes_the_api_key() {
        let port = LlmPort::new(
            config_for("https://gateway.example.com/v1"),
            Some("sk-debug-canary"),
        )
        .expect("port");
        let rendered = format!("{port:?}");
        assert!(!rendered.contains("sk-debug-canary"), "{rendered}");
        assert!(!rendered.contains("sk-debug"), "no prefix leak: {rendered}");
        assert!(
            !rendered.contains("c2stZGVidWctY2FuYXJ5"),
            "no base64 form: {rendered}"
        );
        assert!(rendered.contains("LlmPort"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");

        let keyless =
            LlmPort::new(config_for("https://gateway.example.com/v1"), None).expect("port");
        let rendered = format!("{keyless:?}");
        assert!(!rendered.contains("api_key: Some"), "{rendered}");
    }

    #[test]
    fn error_spellings_are_the_frozen_wire_vocabulary() {
        let codes = [
            (LlmErrorCode::Auth, "auth"),
            (LlmErrorCode::RateLimited, "rate_limited"),
            (LlmErrorCode::Timeout, "timeout"),
            (LlmErrorCode::Network, "network"),
            (LlmErrorCode::BlankResponse, "blank_response"),
            (LlmErrorCode::BadResponse, "bad_response"),
            (LlmErrorCode::SchemaViolation, "schema_violation"),
        ];
        for (code, wire) in codes {
            assert_eq!(code.as_str(), wire);
        }
        let error = LlmError::new(LlmErrorCode::Auth, "x".to_owned(), false);
        assert_eq!(error.to_string(), "auth: x");
    }
}
