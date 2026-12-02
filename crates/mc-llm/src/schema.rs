//! JSON-schema validation for structured model output.
//!
//! The port never trusts the model: every response is parsed as JSON and checked
//! against a [`JsonSchema`] before the typed value reaches the caller. The
//! validator implements the subset the frozen extraction / semantic contracts
//! need — `type`, `properties`, `required`, `additionalProperties`, `items`,
//! `enum`, `const`, `minimum`/`maximum`, `minLength`/`maxLength`,
//! `minItems`/`maxItems` — and reports at most [`MAX_ISSUES`] problems with their
//! JSON path, mirroring the reference implementation's three-issue cap.
//!
//! Unknown schema keywords are ignored (JSON Schema's own rule), so a caller may
//! keep annotations such as `description` in the document.

use serde::de::DeserializeOwned;
use serde_json::Value;

/// How many validation issues one response reports.
pub const MAX_ISSUES: usize = 3;

/// A parsed JSON Schema document (the subset above).
#[derive(Debug, Clone, PartialEq)]
pub struct JsonSchema {
    root: Value,
}

/// Why a schema document could not be used.
#[derive(Debug, thiserror::Error)]
pub enum SchemaError {
    /// The document is not valid JSON.
    #[error("schema is not valid JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
    /// A JSON Schema document must be an object or a boolean.
    #[error("schema must be a JSON object or a boolean")]
    NotASchema,
}

/// Why a model response failed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaViolation {
    issues: Vec<String>,
}

impl SchemaViolation {
    /// The reported problems, each prefixed with its JSON path.
    #[must_use]
    pub fn issues(&self) -> &[String] {
        &self.issues
    }
}

impl std::fmt::Display for SchemaViolation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "输出不符合 schema（{}）", self.issues.join("; "))
    }
}

impl std::error::Error for SchemaViolation {}

impl JsonSchema {
    /// Parses a schema document from JSON text.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaError::InvalidJson`] for malformed JSON and
    /// [`SchemaError::NotASchema`] when the root is neither an object nor a
    /// boolean.
    pub fn parse(text: &str) -> Result<Self, SchemaError> {
        Self::from_value(serde_json::from_str(text)?)
    }

    /// Wraps an already parsed schema document.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaError::NotASchema`] when the root is neither an object
    /// nor a boolean.
    pub fn from_value(root: Value) -> Result<Self, SchemaError> {
        if root.is_object() || root.is_boolean() {
            Ok(Self { root })
        } else {
            Err(SchemaError::NotASchema)
        }
    }

    /// The schema document as JSON.
    #[must_use]
    pub fn root(&self) -> &Value {
        &self.root
    }

    /// Checks `value` against the document; errors carry at most
    /// [`MAX_ISSUES`] problems.
    ///
    /// # Errors
    ///
    /// Returns [`SchemaViolation`] naming every reported problem.
    pub fn validate(&self, value: &Value) -> Result<(), SchemaViolation> {
        let mut issues = Vec::new();
        validate_node(&self.root, value, "<root>", &mut issues);
        if issues.is_empty() {
            return Ok(());
        }
        issues.truncate(MAX_ISSUES);
        Err(SchemaViolation { issues })
    }
}

/// Parses the model's text into JSON: trims it, unwraps one markdown code fence
/// and, as a last resort, takes the outermost `{...}` fragment (models wrap JSON
/// even when told not to).
///
/// # Errors
///
/// Returns a readable message when no JSON value can be recovered.
pub fn extract_json(text: &str) -> Result<Value, String> {
    let mut body = text.trim();
    if let Some(inner) = strip_code_fence(body) {
        body = inner.trim();
    }
    if let Ok(value) = serde_json::from_str(body) {
        return Ok(value);
    }
    if let (Some(first), Some(last)) = (body.find('{'), body.rfind('}'))
        && first < last
        && let Ok(value) = serde_json::from_str(&body[first..=last])
    {
        return Ok(value);
    }
    Err("响应不是合法 JSON".to_owned())
}

/// Extracts JSON, validates it against `schema` and decodes it into `T`.
///
/// `T` should be the typed mirror of the schema (for extraction, the frozen
/// [`mc_shared::extraction::ExtractionResult`]); serde decoding is a second,
/// stricter check that the schema cannot express (no unknown-field tolerance
/// drift).
///
/// # Errors
///
/// Returns a readable message for unparseable JSON, a schema violation or a
/// value that does not decode into `T`.
pub fn decode_checked<T: DeserializeOwned>(schema: &JsonSchema, text: &str) -> Result<T, String> {
    let value = extract_json(text)?;
    schema
        .validate(&value)
        .map_err(|violation| violation.to_string())?;
    serde_json::from_value(value).map_err(|error| format!("输出无法解码为目标类型：{error}"))
}

fn strip_code_fence(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("```")?;
    // The opening fence may carry a language tag on its line.
    let body = &rest[rest.find('\n')? + 1..];
    body.trim_end().strip_suffix("```")
}

fn validate_node(schema: &Value, value: &Value, path: &str, issues: &mut Vec<String>) {
    if issues.len() >= MAX_ISSUES {
        return;
    }
    match schema {
        Value::Bool(true) => {}
        Value::Bool(false) => issues.push(format!("{path}: 不允许任何值")),
        Value::Object(object) => {
            if let Some(expected) = object.get("type")
                && !type_matches(expected, value)
            {
                issues.push(format!("{path}: 类型应为 {}", describe_type(expected)));
                return;
            }
            if let Some(expected) = object.get("const")
                && expected != value
            {
                issues.push(format!("{path}: 值必须等于常量"));
            }
            if let Some(Value::Array(options)) = object.get("enum")
                && !options.contains(value)
            {
                issues.push(format!("{path}: 值不在枚举范围内"));
            }
            match value {
                Value::Object(map) => validate_object(object, map, path, issues),
                Value::Array(items) => validate_array(object, items, path, issues),
                Value::String(text) => validate_string(object, text, path, issues),
                Value::Number(number) => validate_number(object, number, path, issues),
                Value::Bool(_) | Value::Null => {}
            }
        }
        // A malformed keyword is ignored, matching JSON Schema's own rule.
        _ => {}
    }
}

fn validate_object(
    schema: &serde_json::Map<String, Value>,
    map: &serde_json::Map<String, Value>,
    path: &str,
    issues: &mut Vec<String>,
) {
    let properties = schema.get("properties").and_then(Value::as_object);
    if let Some(Value::Array(required)) = schema.get("required") {
        for key in required {
            if let Some(key) = key.as_str()
                && !map.contains_key(key)
            {
                issues.push(format!("{}: 缺少必填字段", child_path(path, key)));
            }
        }
    }
    if let Some(properties) = properties {
        for (key, subschema) in properties {
            if let Some(child) = map.get(key) {
                validate_node(subschema, child, &child_path(path, key), issues);
            }
        }
    }
    match schema.get("additionalProperties") {
        Some(Value::Bool(false)) => {
            for key in map.keys() {
                let known = properties.is_some_and(|properties| properties.contains_key(key));
                if !known {
                    issues.push(format!("{}: 未知字段", child_path(path, key)));
                }
            }
        }
        Some(extra @ Value::Object(_)) => {
            for (key, child) in map {
                let known = properties.is_some_and(|properties| properties.contains_key(key));
                if !known {
                    validate_node(extra, child, &child_path(path, key), issues);
                }
            }
        }
        _ => {}
    }
}

fn validate_array(
    schema: &serde_json::Map<String, Value>,
    items: &[Value],
    path: &str,
    issues: &mut Vec<String>,
) {
    let length = items.len() as u64;
    if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
        && length < min
    {
        issues.push(format!("{path}: 数量少于 {min}"));
    }
    if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
        && length > max
    {
        issues.push(format!("{path}: 数量超过 {max}"));
    }
    if let Some(subschema) = schema.get("items") {
        for (index, item) in items.iter().enumerate() {
            validate_node(subschema, item, &index_path(path, index), issues);
        }
    }
}

fn validate_string(
    schema: &serde_json::Map<String, Value>,
    text: &str,
    path: &str,
    issues: &mut Vec<String>,
) {
    let length = text.chars().count() as u64;
    if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
        && length < min
    {
        issues.push(format!("{path}: 长度少于 {min}"));
    }
    if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
        && length > max
    {
        issues.push(format!("{path}: 长度超过 {max}"));
    }
}

fn validate_number(
    schema: &serde_json::Map<String, Value>,
    number: &serde_json::Number,
    path: &str,
    issues: &mut Vec<String>,
) {
    let Some(value) = number.as_f64() else {
        return;
    };
    if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
        && value < min
    {
        issues.push(format!("{path}: 小于最小值 {min}"));
    }
    if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
        && value > max
    {
        issues.push(format!("{path}: 大于最大值 {max}"));
    }
}

fn child_path(parent: &str, key: &str) -> String {
    if parent == "<root>" {
        key.to_owned()
    } else {
        format!("{parent}.{key}")
    }
}

fn index_path(parent: &str, index: usize) -> String {
    format!("{parent}[{index}]")
}

fn type_matches(expected: &Value, value: &Value) -> bool {
    match expected {
        Value::String(kind) => type_name_matches(kind, value),
        Value::Array(kinds) => kinds
            .iter()
            .filter_map(Value::as_str)
            .any(|kind| type_name_matches(kind, value)),
        _ => true,
    }
}

fn type_name_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value.as_f64().is_some_and(|number| number.fract() == 0.0)
        }
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        // Unknown type names are ignored, as JSON Schema advises.
        _ => true,
    }
}

fn describe_type(expected: &Value) -> String {
    match expected {
        Value::String(kind) => kind.clone(),
        Value::Array(kinds) => kinds
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" | "),
        _ => "unknown".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_shared::extraction::ExtractionResult;
    use serde_json::json;

    fn extraction_schema() -> JsonSchema {
        JsonSchema::parse(
            r#"{
              "type": "object",
              "required": ["items"],
              "additionalProperties": false,
              "properties": {
                "items": {
                  "type": "array",
                  "maxItems": 12,
                  "items": {
                    "type": "object",
                    "required": ["title", "owner", "kind", "evidenceQuote", "confidence"],
                    "properties": {
                      "title": { "type": "string", "minLength": 2 },
                      "owner": { "type": "string", "enum": ["me", "other", "unassigned", "everyone"] },
                      "kind": { "type": "string", "enum": ["action", "deadline", "window"] },
                      "evidenceQuote": { "type": "string", "minLength": 2 },
                      "confidence": { "type": "number", "minimum": 0, "maximum": 1 }
                    }
                  }
                },
                "noTasks": { "type": "boolean" }
              }
            }"#,
        )
        .expect("extraction schema")
    }

    fn valid_answer() -> Value {
        json!({
            "items": [{
                "title": "提交项目计划",
                "owner": "me",
                "kind": "action",
                "evidenceQuote": "请在本周五前提交项目计划",
                "confidence": 0.9
            }],
            "noTasks": false
        })
    }

    #[test]
    fn a_valid_payload_passes_and_decodes_into_the_frozen_type() {
        let schema = extraction_schema();
        assert_eq!(schema.validate(&valid_answer()), Ok(()));

        let text = valid_answer().to_string();
        let decoded: ExtractionResult = decode_checked(&schema, &text).expect("decode");
        assert_eq!(decoded.items.len(), 1);
        assert_eq!(decoded.items[0].title, "提交项目计划");
        assert!(!decoded.no_tasks);
    }

    #[test]
    fn type_required_enum_and_additional_property_violations_are_reported() {
        let schema = extraction_schema();

        let missing = json!({ "noTasks": true });
        let violation = schema.validate(&missing).expect_err("missing items");
        assert!(violation.to_string().contains("缺少必填字段"));

        let wrong_enum = json!({
            "items": [{
                "title": "提交计划", "owner": "boss", "kind": "action",
                "evidenceQuote": "请提交", "confidence": 0.5
            }]
        });
        let violation = schema.validate(&wrong_enum).expect_err("bad enum");
        assert!(violation.to_string().contains("枚举"), "{violation}");

        let extra = json!({ "items": [], "bogus": 1 });
        let violation = schema.validate(&extra).expect_err("extra field");
        assert!(violation.to_string().contains("未知字段"), "{violation}");

        let wrong_type = json!({ "items": "nope" });
        let violation = schema.validate(&wrong_type).expect_err("wrong type");
        assert!(
            violation.to_string().contains("类型应为 array"),
            "{violation}"
        );
    }

    #[test]
    fn array_and_number_bounds_are_enforced() {
        let schema = extraction_schema();

        let too_many = json!({ "items": vec![valid_answer()["items"][0].clone(); 13] });
        let violation = schema.validate(&too_many).expect_err("13 items");
        assert!(violation.to_string().contains("数量超过 12"), "{violation}");

        let mut too_confident = valid_answer();
        too_confident["items"][0]["confidence"] = json!(1.5);
        let violation = schema.validate(&too_confident).expect_err("confidence");
        assert!(violation.to_string().contains("最大值"), "{violation}");

        let mut too_short = valid_answer();
        too_short["items"][0]["title"] = json!("x");
        let violation = schema.validate(&too_short).expect_err("title");
        assert!(violation.to_string().contains("长度少于 2"), "{violation}");
    }

    #[test]
    fn integer_and_union_types_follow_json_schema() {
        let integer = JsonSchema::parse(r#"{ "type": "integer" }"#).expect("schema");
        assert!(integer.validate(&json!(3)).is_ok());
        assert!(integer.validate(&json!(3.5)).is_err());
        assert!(integer.validate(&json!("3")).is_err());

        let union = JsonSchema::parse(r#"{ "type": ["string", "null"] }"#).expect("schema");
        assert!(union.validate(&json!("x")).is_ok());
        assert!(union.validate(&Value::Null).is_ok());
        assert!(union.validate(&json!(1)).is_err());
    }

    #[test]
    fn const_and_boolean_schemas_are_honoured() {
        let constant = JsonSchema::parse(r#"{ "const": "ok" }"#).expect("schema");
        assert!(constant.validate(&json!("ok")).is_ok());
        assert!(constant.validate(&json!("nope")).is_err());

        let allow = JsonSchema::parse("true").expect("schema");
        assert!(allow.validate(&json!({"anything": 1})).is_ok());
        let deny = JsonSchema::parse("false").expect("schema");
        assert!(deny.validate(&Value::Null).is_err());
    }

    #[test]
    fn at_most_three_issues_are_reported() {
        let schema = JsonSchema::parse(
            r#"{
                "type": "object",
                "additionalProperties": false,
                "required": ["a", "b", "c", "d"]
            }"#,
        )
        .expect("schema");
        let violation = schema.validate(&json!({})).expect_err("four issues");
        assert_eq!(violation.issues().len(), MAX_ISSUES);
    }

    #[test]
    fn extract_json_accepts_fences_and_surrounding_prose() {
        assert_eq!(extract_json(r#"{"a":1}"#).expect("plain"), json!({"a": 1}));
        assert_eq!(
            extract_json("```json\n{\"a\":1}\n```").expect("fenced"),
            json!({"a": 1})
        );
        assert_eq!(
            extract_json("```\n{\"a\":1}\n```").expect("untagged fence"),
            json!({"a": 1})
        );
        assert_eq!(
            extract_json("这是结果：{\"a\":1} 请查收").expect("prose"),
            json!({"a": 1})
        );
        assert!(extract_json("not json at all").is_err());
        assert!(extract_json("").is_err());
    }

    #[test]
    fn a_malformed_schema_document_is_rejected() {
        assert!(matches!(
            JsonSchema::parse("{not json"),
            Err(SchemaError::InvalidJson(_))
        ));
        assert!(matches!(
            JsonSchema::parse("[1, 2]"),
            Err(SchemaError::NotASchema)
        ));
    }

    #[test]
    fn a_schema_valid_payload_that_cannot_decode_names_the_problem() {
        let schema = JsonSchema::parse(r#"{ "type": "object" }"#).expect("schema");
        let error = decode_checked::<ExtractionResult>(&schema, r#"{"items": "wrong"}"#)
            .expect_err("cannot decode");
        assert!(error.contains("无法解码"), "{error}");
    }
}
