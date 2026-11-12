//! Semantic predicates backed by the LLM port.
//!
//! A semantic leaf is a natural-language predicate ("正文在催进度") that only the
//! model can judge. Everything around that judgement is deterministic and
//! frozen here:
//!
//! * **prompt versioning** — [`SEMANTIC_PROMPT_VERSION`] is part of the cache
//!   key, so editing a prompt invalidates every cached answer;
//! * **cache key** = email id + normalised expression + prompt version +
//!   provider/model, NUL-separated so no field can forge another;
//! * **one round = one email** — the engine collects the unique semantic
//!   expressions of every enabled rule and calls [`SemanticEvaluator::evaluate_all`]
//!   once, so model calls never exceed the number of unique leaves and rules
//!   sharing an expression share one call;
//! * **failure policy** — a failed call yields `false`, is *not* cached, and is
//!   retried on the next round; nothing here can fail the sync pipeline.
//!
//! The port is used directly (no indirection): [`LlmPort::structured`] validates
//! `{"match": boolean}` against a JSON schema and owns the repair retries, so
//! this module never parses model text by hand.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

use chrono::{SecondsFormat, Utc};
use mc_llm::port::{LlmPort, StructuredRequest};
use mc_llm::schema::JsonSchema;
use mc_shared::domain::LlmProtocol;
use mc_shared::rules::SemanticLeaf;
use serde::Deserialize;
use serde_json::json;

use crate::ast::normalize_semantic_expression;
use crate::fields::RuleEmail;
use crate::normalize::collapse_whitespace;

/// Version of the system/user prompt below. Bump it whenever either template
/// changes: it is part of the cache key, so cached answers are invalidated.
pub const SEMANTIC_PROMPT_VERSION: &str = "2026-11-12.1";

/// Body excerpt (in characters) sent to the model; the whole body is never
/// shipped, both for cost and to keep the prompt bounded.
pub const SEMANTIC_MAX_BODY_CHARS: usize = 4_000;

/// Longest failure message kept in a [`SemanticFailure`].
const FAILURE_MESSAGE_CHARS: usize = 300;

/// The judge instruction. The four lines are frozen together with
/// [`SEMANTIC_PROMPT_VERSION`].
const SYSTEM_PROMPT: &str = concat!(
    "你是邮件分类判定器。\n",
    "给你一封邮件的元数据与正文摘录，以及一条自然语言条件；判断这封邮件是否满足该条件。\n",
    "只依据给出的内容判断，不要脑补；无法判断时按不满足处理。\n",
    "只输出 JSON：{\"match\": true} 或 {\"match\": false}。",
);

/// The model's structured answer.
#[derive(Debug, Deserialize)]
struct SemanticAnswer {
    #[serde(rename = "match")]
    matches: bool,
}

/// Schema handed to [`LlmPort::structured`]; the port rejects anything else.
static ANSWER_SCHEMA: LazyLock<JsonSchema> = LazyLock::new(|| {
    JsonSchema::from_value(json!({
        "type": "object",
        "properties": {"match": {"type": "boolean"}},
        "required": ["match"],
        "additionalProperties": false
    }))
    .expect("the semantic answer schema is a static object")
});

/// One cached answer. The metadata lets a custom cache reject an entry whose
/// prompt version/provider/model no longer match, even if it ignores the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticCacheEntry {
    /// The model's answer.
    pub value: bool,
    /// Prompt version that produced the answer.
    pub prompt_version: String,
    /// Provider identity (`protocol@baseUrl`) that produced the answer.
    pub provider: String,
    /// Model name that produced the answer.
    pub model: String,
    /// RFC 3339 timestamp of the answer.
    pub updated_at: String,
}

/// Replaceable answer cache. The default is [`InMemorySemanticCache`]; a
/// persistent implementation (store-backed) uses the same [`semantic_cache_key`]
/// convention.
pub trait SemanticCache: Send + Sync {
    /// Returns the entry stored under `key`, if any.
    fn get(&self, key: &str) -> Option<SemanticCacheEntry>;

    /// Stores (or replaces) the entry under `key`.
    fn set(&self, key: &str, entry: SemanticCacheEntry);
}

/// Process-local cache shared across rounds and rules.
#[derive(Debug, Default)]
pub struct InMemorySemanticCache {
    entries: Mutex<HashMap<String, SemanticCacheEntry>>,
}

impl InMemorySemanticCache {
    /// Creates an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of cached answers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .map(|entries| entries.len())
            .unwrap_or(0)
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops every cached answer.
    pub fn clear(&self) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
    }
}

impl SemanticCache for InMemorySemanticCache {
    fn get(&self, key: &str) -> Option<SemanticCacheEntry> {
        self.entries.lock().ok()?.get(key).cloned()
    }

    fn set(&self, key: &str, entry: SemanticCacheEntry) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(key.to_owned(), entry);
        }
    }
}

/// One failed judgement, already redacted and length-capped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticFailure {
    /// Local id of the email being judged.
    pub email_id: String,
    /// Normalised expression (never the body).
    pub expr: String,
    /// [`mc_llm::port::LlmErrorCode::as_str`] value, or `unknown`.
    pub code: String,
    /// Readable, bounded explanation; never contains credentials or the body.
    pub message: String,
}

/// Outcome of one round of semantic evaluation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SemanticRoundResult {
    /// Normalised expression → answer; failures are present as `false`.
    pub values: BTreeMap<String, bool>,
    /// Unique (non-empty, normalised) expressions requested this round.
    pub requested: usize,
    /// Model calls actually made this round (cache hits excluded).
    pub calls: usize,
    /// Expressions served from the cache.
    pub cache_hits: usize,
    /// Judgements that failed this round (all `false` in `values`).
    pub failures: Vec<SemanticFailure>,
}

/// Semantic-leaf evaluator: one instance per LLM configuration, holding a
/// cache that survives across rounds.
pub struct SemanticEvaluator {
    llm: LlmPort,
    cache: Arc<dyn SemanticCache>,
    prompt_version: String,
    max_body_chars: usize,
    provider: String,
    model: String,
}

impl SemanticEvaluator {
    /// Builds an evaluator with a process-local cache and the frozen prompt.
    #[must_use]
    pub fn new(llm: LlmPort) -> Self {
        let provider = provider_identity(&llm);
        let model = llm.model().to_owned();
        Self {
            llm,
            cache: Arc::new(InMemorySemanticCache::new()),
            prompt_version: SEMANTIC_PROMPT_VERSION.to_owned(),
            max_body_chars: SEMANTIC_MAX_BODY_CHARS,
            provider,
            model,
        }
    }

    /// Replaces the cache (e.g. a persistent one shared by several evaluators).
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<dyn SemanticCache>) -> Self {
        self.cache = cache;
        self
    }

    /// Overrides the prompt version (tests; or a deliberate cache reset).
    #[must_use]
    pub fn with_prompt_version(mut self, version: impl Into<String>) -> Self {
        self.prompt_version = version.into();
        self
    }

    /// Overrides the body excerpt length.
    #[must_use]
    pub fn with_max_body_chars(mut self, max_body_chars: usize) -> Self {
        self.max_body_chars = max_body_chars;
        self
    }

    /// The prompt version in use.
    #[must_use]
    pub fn prompt_version(&self) -> &str {
        &self.prompt_version
    }

    /// The provider identity used in the cache key.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// The model name used in the cache key.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Cache key for one email/expression pair under the current configuration.
    #[must_use]
    pub fn cache_key(&self, email_id: &str, expression: &str) -> String {
        semantic_cache_key(
            email_id,
            expression,
            &self.prompt_version,
            &self.provider,
            &self.model,
        )
    }

    /// Judges one expression; a failure is `false` (never an error).
    pub async fn evaluate(&self, email_id: &str, email: &RuleEmail, expression: &str) -> bool {
        let round = self.evaluate_all(email_id, email, &[expression]).await;
        round
            .values
            .get(&normalize_semantic_expression(expression))
            .copied()
            .unwrap_or(false)
    }

    /// Judges one AST leaf; a failure is `false`.
    pub async fn evaluate_leaf(
        &self,
        email_id: &str,
        email: &RuleEmail,
        leaf: &SemanticLeaf,
    ) -> bool {
        self.evaluate(email_id, email, &leaf.expr).await
    }

    /// Judges every unique expression of one round against one email.
    ///
    /// Expressions are normalised and de-duplicated first; cached answers are
    /// served without a call; each miss makes exactly one call. A failed call
    /// produces `false`, is not cached, and does not stop the remaining leaves.
    pub async fn evaluate_all(
        &self,
        email_id: &str,
        email: &RuleEmail,
        expressions: &[&str],
    ) -> SemanticRoundResult {
        let unique = unique_expressions(expressions);
        let mut values = BTreeMap::new();
        let mut failures = Vec::new();
        let mut misses = Vec::new();
        let mut cache_hits = 0;

        for expression in &unique {
            let key = self.cache_key(email_id, expression);
            match self.cache.get(&key) {
                Some(entry) if self.entry_is_current(&entry) => {
                    values.insert(expression.clone(), entry.value);
                    cache_hits += 1;
                }
                _ => misses.push(expression.clone()),
            }
        }

        let mut calls = 0;
        for expression in &misses {
            calls += 1;
            let prompt = build_user_prompt(email, expression, self.max_body_chars);
            let request = StructuredRequest {
                system: SYSTEM_PROMPT,
                user: &prompt,
                max_repairs: None,
            };
            match self
                .llm
                .structured::<SemanticAnswer>(&ANSWER_SCHEMA, &request)
                .await
            {
                Ok(answer) => {
                    let value = answer.value.matches;
                    values.insert(expression.clone(), value);
                    self.cache.set(
                        &self.cache_key(email_id, expression),
                        SemanticCacheEntry {
                            value,
                            prompt_version: self.prompt_version.clone(),
                            provider: self.provider.clone(),
                            model: self.model.clone(),
                            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                        },
                    );
                }
                Err(error) => {
                    // Failure is false and is NOT cached: the next round retries.
                    values.insert(expression.clone(), false);
                    failures.push(SemanticFailure {
                        email_id: email_id.to_owned(),
                        expr: expression.clone(),
                        code: error.code.as_str().to_owned(),
                        message: clamp_message(&error.message),
                    });
                }
            }
        }

        SemanticRoundResult {
            values,
            requested: unique.len(),
            calls,
            cache_hits,
            failures,
        }
    }

    /// Whether a cached answer still matches this evaluator's configuration.
    fn entry_is_current(&self, entry: &SemanticCacheEntry) -> bool {
        entry.prompt_version == self.prompt_version
            && entry.provider == self.provider
            && entry.model == self.model
    }
}

/// The frozen cache-key convention: five NUL-separated fields. Exposed so a
/// persistent cache implementation composes exactly the same keys.
#[must_use]
pub fn semantic_cache_key(
    email_id: &str,
    expression: &str,
    prompt_version: &str,
    provider: &str,
    model: &str,
) -> String {
    let normalized = normalize_semantic_expression(expression);
    [
        email_id,
        normalized.as_str(),
        prompt_version,
        provider,
        model,
    ]
    .join("\u{0}")
}

/// The expression of a leaf in its normalised, cache-key form.
#[must_use]
pub fn expression_of(leaf: &SemanticLeaf) -> String {
    normalize_semantic_expression(&leaf.expr)
}

/// Normalises and de-duplicates expressions, dropping empty ones and keeping
/// first-seen order.
fn unique_expressions(expressions: &[&str]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut unique = Vec::new();
    for raw in expressions {
        let expression = normalize_semantic_expression(raw);
        if expression.is_empty() || !seen.insert(expression.clone()) {
            continue;
        }
        unique.push(expression);
    }
    unique
}

/// `protocol@baseUrl`: the stable provider identity of a configuration. The
/// label/id are deliberately excluded, so renaming a provider does not drop its
/// cache while pointing at a different endpoint does.
fn provider_identity(llm: &LlmPort) -> String {
    let config = llm.config();
    let protocol = match config.protocol {
        LlmProtocol::OpenaiCompatible => "openai-compatible",
        LlmProtocol::AnthropicMessages => "anthropic-messages",
    };
    format!("{protocol}@{}", config.base_url)
}

/// The user prompt: metadata, a bounded body excerpt and the predicate.
fn build_user_prompt(email: &RuleEmail, expression: &str, max_body_chars: usize) -> String {
    let body = collapse_whitespace(&email.body_text);
    let excerpt = truncate_chars(&body, max_body_chars);
    let mut lines = vec![
        format!(
            "发件人：{} <{}>",
            email.from_name.as_deref().unwrap_or(""),
            email.from_email
        ),
        format!("收件人：{}", email.to.join("; ")),
    ];
    if !email.cc.is_empty() {
        lines.push(format!("抄送：{}", email.cc.join("; ")));
    }
    lines.push(format!("主题：{}", email.subject));
    lines.push(format!("时间：{}", email.sent_at));
    lines.push(String::new());
    lines.push("正文：".to_owned());
    lines.push(excerpt);
    lines.push(String::new());
    lines.push(format!("条件：{expression}"));
    lines.join("\n")
}

/// Truncates by characters (never splitting a code point) and marks the cut.
fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut kept: String = text.chars().take(limit).collect();
    kept.push('…');
    kept
}

/// Collapses whitespace and caps a failure message.
fn clamp_message(message: &str) -> String {
    truncate_chars(&collapse_whitespace(message), FAILURE_MESSAGE_CHARS)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use mc_shared::domain::LlmConfig;
    use serde_json::json;

    use super::*;

    fn config(base_url: String, model: &str) -> LlmConfig {
        LlmConfig {
            id: "semantic-test".to_owned(),
            label: "semantic-test".to_owned(),
            protocol: LlmProtocol::OpenaiCompatible,
            base_url,
            model: model.to_owned(),
            api_key_ref: None,
            temperature: 0.0,
            max_tokens: 64,
            timeout_ms: 5_000,
            is_default: true,
        }
    }

    fn port(mock: &MockLlm, model: &str) -> LlmPort {
        LlmPort::new(config(mock.base_url(), model), None).expect("llm port")
    }

    fn email() -> RuleEmail {
        RuleEmail {
            from_name: Some("张三".to_owned()),
            from_email: "zhangsan@example.com".to_owned(),
            to: vec!["me@example.com".to_owned()],
            cc: vec!["team@example.com".to_owned()],
            subject: "项目进度".to_owned(),
            body_text: "请在周五前提交项目计划。".to_owned(),
            sent_at: "2026-11-12T00:00:00.000Z".to_owned(),
            ..RuleEmail::default()
        }
    }

    /// Minimal OpenAI-compatible endpoint backed by a real TCP listener, so the
    /// evaluator is exercised through the real [`LlmPort`] HTTP path.
    struct MockLlm {
        address: SocketAddr,
        requests: Arc<AtomicUsize>,
        bodies: Arc<Mutex<Vec<String>>>,
    }

    impl MockLlm {
        /// Always answers `reply` (every request gets the same model answer).
        fn start(reply: &str) -> Self {
            let payload =
                json!({"choices": [{"message": {"role": "assistant", "content": reply}}]})
                    .to_string();
            Self::new(vec![(200, payload)], true)
        }

        /// Always answers HTTP 500, so every call is a typed transport failure.
        fn failing() -> Self {
            Self::new(vec![(500, "upstream down".to_owned())], true)
        }

        /// Answers each scripted response once, in order; extra requests get 500.
        fn sequence(responses: Vec<(u16, String)>) -> Self {
            Self::new(responses, false)
        }

        fn new(responses: Vec<(u16, String)>, repeat_last: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock listener");
            let address = listener.local_addr().expect("mock address");
            let requests = Arc::new(AtomicUsize::new(0));
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let counter = Arc::clone(&requests);
            let recorder = Arc::clone(&bodies);
            let queue = Mutex::new(VecDeque::from(responses));
            let _ = thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let Some(body) = read_request(&mut stream) else {
                        continue;
                    };
                    counter.fetch_add(1, Ordering::SeqCst);
                    recorder.lock().expect("bodies").push(body);
                    let (status, payload) = {
                        let mut queue = queue.lock().expect("responses");
                        match queue.pop_front() {
                            Some(response) => {
                                if repeat_last {
                                    queue.push_back(response.clone());
                                }
                                response
                            }
                            None => (500, "no scripted response".to_owned()),
                        }
                    };
                    let response = format!(
                        "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            });
            Self {
                address,
                requests,
                bodies,
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}/v1", self.address)
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        fn bodies(&self) -> Vec<String> {
            self.bodies.lock().expect("bodies").clone()
        }
    }

    /// Reads one HTTP request and returns its body.
    fn read_request(stream: &mut TcpStream) -> Option<String> {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 2048];
        loop {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let Some(head_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buffer[..head_end]).to_ascii_lowercase();
            let content_length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let body_start = head_end + 4;
            while buffer.len() < body_start + content_length {
                let read = stream.read(&mut chunk).ok()?;
                if read == 0 {
                    return None;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            return Some(
                String::from_utf8_lossy(&buffer[body_start..body_start + content_length])
                    .into_owned(),
            );
        }
    }

    #[test]
    fn unique_expressions_normalize_and_drop_duplicates_and_empties() {
        let unique = unique_expressions(&[" 催进度 ", "催进度", "催  进度", "", "   "]);
        assert_eq!(unique, vec!["催进度".to_owned(), "催 进度".to_owned()]);
    }

    #[test]
    fn cache_key_is_nul_separated_and_includes_every_dimension() {
        let key = semantic_cache_key("m1", " 催进度 ", "v1", "provider", "model");
        assert_eq!(key, "m1\u{0}催进度\u{0}v1\u{0}provider\u{0}model");

        assert_ne!(
            key,
            semantic_cache_key("m2", "催进度", "v1", "provider", "model")
        );
        assert_ne!(
            key,
            semantic_cache_key("m1", "催进度", "v2", "provider", "model")
        );
        assert_ne!(
            key,
            semantic_cache_key("m1", "催进度", "v1", "other", "model")
        );
        assert_ne!(
            key,
            semantic_cache_key("m1", "催进度", "v1", "provider", "other")
        );
        assert_eq!(
            key,
            semantic_cache_key("m1", "催进度", "v1", "provider", "model"),
            "normalisation makes the key stable"
        );
    }

    #[test]
    fn user_prompt_carries_the_metadata_and_a_bounded_body_excerpt() {
        let prompt = build_user_prompt(&email(), "正文在催进度", 20);
        assert!(prompt.contains("发件人：张三 <zhangsan@example.com>"));
        assert!(prompt.contains("收件人：me@example.com"));
        assert!(prompt.contains("抄送：team@example.com"));
        assert!(prompt.contains("主题：项目进度"));
        assert!(prompt.contains("时间：2026-11-12T00:00:00.000Z"));
        assert!(prompt.contains("条件：正文在催进度"));

        let long = RuleEmail {
            body_text: "一".repeat(100),
            ..email()
        };
        let prompt = build_user_prompt(&long, "x", 20);
        assert!(prompt.contains(&"一".repeat(20)));
        assert!(!prompt.contains(&"一".repeat(21)), "the body is truncated");
    }

    #[tokio::test]
    async fn one_round_dedupes_and_the_next_round_is_served_from_cache() {
        let mock = MockLlm::start("{\"match\": true}");
        let evaluator = SemanticEvaluator::new(port(&mock, "model-a"));

        let round = evaluator
            .evaluate_all(
                "mail-1",
                &email(),
                &[" 正文在催进度 ", "正文在催进度", "正文在催进度"],
            )
            .await;
        assert_eq!(round.requested, 1, "duplicates collapse to one leaf");
        assert_eq!(round.calls, 1);
        assert_eq!(round.cache_hits, 0);
        assert_eq!(round.values.get("正文在催进度"), Some(&true));
        assert!(round.failures.is_empty());
        assert_eq!(mock.requests(), 1);
        assert!(
            mock.bodies().join("\n").contains("条件：正文在催进度"),
            "the predicate reaches the model"
        );

        let second = evaluator
            .evaluate_all("mail-1", &email(), &["正文在催进度"])
            .await;
        assert_eq!(second.calls, 0, "a cache hit makes no model call");
        assert_eq!(second.cache_hits, 1);
        assert_eq!(second.values.get("正文在催进度"), Some(&true));
        assert_eq!(mock.requests(), 1);
    }

    #[tokio::test]
    async fn a_different_provider_model_or_prompt_version_misses_the_cache() {
        let mock = MockLlm::start("{\"match\": true}");
        let cache: Arc<InMemorySemanticCache> = Arc::new(InMemorySemanticCache::new());

        let first = SemanticEvaluator::new(port(&mock, "model-a")).with_cache(cache.clone());
        first.evaluate_all("mail-1", &email(), &["催进度"]).await;
        assert_eq!(mock.requests(), 1);
        assert_eq!(cache.len(), 1);

        let other_model = SemanticEvaluator::new(port(&mock, "model-b")).with_cache(cache.clone());
        let round = other_model
            .evaluate_all("mail-1", &email(), &["催进度"])
            .await;
        assert_eq!(round.cache_hits, 0);
        assert_eq!(round.calls, 1);
        assert_eq!(mock.requests(), 2, "model is part of the cache key");

        let other_prompt = SemanticEvaluator::new(port(&mock, "model-b"))
            .with_cache(cache.clone())
            .with_prompt_version("2099-01-01.1");
        let round = other_prompt
            .evaluate_all("mail-1", &email(), &["催进度"])
            .await;
        assert_eq!(round.calls, 1);
        assert_eq!(
            mock.requests(),
            3,
            "prompt version is part of the cache key"
        );

        let same = SemanticEvaluator::new(port(&mock, "model-b"))
            .with_cache(cache.clone())
            .with_prompt_version(SEMANTIC_PROMPT_VERSION);
        let round = same.evaluate_all("mail-1", &email(), &["催进度"]).await;
        assert_eq!(round.cache_hits, 1, "the model-b answer is reused");
        assert_eq!(round.calls, 0);
    }

    #[tokio::test]
    async fn a_failure_is_false_not_cached_and_is_retried_next_round() {
        let mock = MockLlm::failing();
        let evaluator = SemanticEvaluator::new(port(&mock, "model-a"));

        let round = evaluator
            .evaluate_all("mail-1", &email(), &["催进度"])
            .await;
        assert_eq!(round.values.get("催进度"), Some(&false));
        assert_eq!(round.calls, 1);
        assert_eq!(round.failures.len(), 1);
        assert_eq!(round.failures[0].code, "network");
        assert!(round.failures[0].message.contains("上游错误"));
        assert_eq!(round.failures[0].expr, "催进度");
        assert_eq!(mock.requests(), 1);

        let retried = evaluator
            .evaluate_all("mail-1", &email(), &["催进度"])
            .await;
        assert_eq!(
            retried.calls, 1,
            "a failure is not cached; the round retries"
        );
        assert_eq!(mock.requests(), 2);
    }

    #[tokio::test]
    async fn one_failing_leaf_does_not_stop_the_other_leaves() {
        let mock = MockLlm::sequence(vec![
            (
                200,
                json!({"choices": [{"message": {"content": "{\"match\": true}"}}]}).to_string(),
            ),
            (500, "transient".to_owned()),
            (
                200,
                json!({"choices": [{"message": {"content": "{\"match\": false}"}}]}).to_string(),
            ),
        ]);
        let evaluator = SemanticEvaluator::new(port(&mock, "model-a"));

        let round = evaluator
            .evaluate_all("mail-1", &email(), &["第一个", "第二个", "第三个"])
            .await;
        assert_eq!(round.requested, 3);
        assert_eq!(round.calls, 3);
        assert_eq!(round.values.get("第一个"), Some(&true));
        assert_eq!(round.values.get("第二个"), Some(&false), "failure is false");
        assert_eq!(round.values.get("第三个"), Some(&false));
        assert_eq!(round.failures.len(), 1, "only the failing leaf is reported");
        assert_eq!(round.failures[0].expr, "第二个");
        assert_eq!(mock.requests(), 3);
    }

    #[tokio::test]
    async fn empty_expressions_make_no_calls_and_evaluate_single_returns_false() {
        let mock = MockLlm::start("{\"match\": true}");
        let evaluator = SemanticEvaluator::new(port(&mock, "model-a"));

        let round = evaluator
            .evaluate_all("mail-1", &email(), &["", "   "])
            .await;
        assert_eq!(round.requested, 0);
        assert_eq!(round.calls, 0);
        assert!(round.values.is_empty());
        assert_eq!(mock.requests(), 0);

        assert!(
            !evaluator.evaluate("mail-1", &email(), "   ").await,
            "an empty predicate is false without a call"
        );
        assert_eq!(mock.requests(), 0);
    }

    #[tokio::test]
    async fn evaluate_leaf_judges_the_leaf_expression() {
        let mock = MockLlm::start("{\"match\": true}");
        let evaluator = SemanticEvaluator::new(port(&mock, "model-a"));
        let leaf = SemanticLeaf {
            expr: " 正文在催进度 ".to_owned(),
        };

        assert!(evaluator.evaluate_leaf("mail-1", &email(), &leaf).await);
        assert_eq!(expression_of(&leaf), "正文在催进度");
        assert_eq!(mock.requests(), 1);
    }

    #[tokio::test]
    async fn a_stale_entry_from_a_custom_cache_is_a_miss() {
        let mock = MockLlm::start("{\"match\": true}");
        let cache: Arc<InMemorySemanticCache> = Arc::new(InMemorySemanticCache::new());
        let evaluator = SemanticEvaluator::new(port(&mock, "model-a")).with_cache(cache.clone());

        // Poison the key with an entry from another provider: the entry
        // metadata must reject it even though the key matched.
        let key = evaluator.cache_key("mail-1", "催进度");
        cache.set(
            &key,
            SemanticCacheEntry {
                value: false,
                prompt_version: SEMANTIC_PROMPT_VERSION.to_owned(),
                provider: "somebody-else".to_owned(),
                model: "model-a".to_owned(),
                updated_at: "2026-11-12T00:00:00.000Z".to_owned(),
            },
        );

        let round = evaluator
            .evaluate_all("mail-1", &email(), &["催进度"])
            .await;
        assert_eq!(round.cache_hits, 0);
        assert_eq!(round.calls, 1);
        assert_eq!(round.values.get("催进度"), Some(&true));
        assert_eq!(
            cache.get(&key).map(|entry| entry.provider),
            Some("openai-compatible@".to_owned() + &mock.base_url()),
            "the stale entry was replaced by the current answer"
        );
    }
}
