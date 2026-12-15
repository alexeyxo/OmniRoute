// Subset emitted by dashboard-schemas.mjs. A failed check never mutates storage.
use super::*;
use anyhow::Context;
use std::sync::LazyLock;
static SCHEMAS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/dashboard-schemas.json"))
        .expect("embedded dashboard schemas")
});

pub(super) fn parse(v: Value, s: &Value) -> Result<Value> {
    if let Some(expected) = s.get("const") {
        ensure!(&v == expected, "Invalid literal");
    }
    if let Some(choices) = s["oneOf"].as_array() {
        let mut matches = choices
            .iter()
            .filter_map(|item| parse(v.clone(), item).ok());
        let out = matches.next().context("No matching variant")?;
        ensure!(matches.next().is_none(), "Ambiguous variant");
        return Ok(out);
    }
    if s.as_object().is_some_and(|schema| schema.is_empty()) {
        return Ok(v);
    }
    if let Some(choices) = s["anyOf"].as_array() {
        return choices
            .iter()
            .find_map(|item| parse(v.clone(), item).ok())
            .context("Invalid type");
    }
    // Zod emits nullable scalar fields as a JSON Schema type array.
    if let Some(types) = s["type"].as_array() {
        return types
            .iter()
            .find_map(|ty| {
                let mut variant = s.clone();
                variant["type"] = ty.clone();
                parse(v.clone(), &variant).ok()
            })
            .context("Invalid type");
    }
    let out = match s["type"].as_str() {
        Some("null") if v.is_null() => v,
        Some("boolean") if v.is_boolean() => v,
        Some("string") => {
            let text = v.as_str().context("Expected text")?;
            let text = if s["trim"] == true { text.trim() } else { text };
            let n = text.encode_utf16().count() as u64;
            ensure!(
                n >= s["minLength"].as_u64().unwrap_or_default()
                    && n <= s["maxLength"].as_u64().unwrap_or(u64::MAX),
                "Invalid length"
            );
            json!(text)
        }
        Some(kind @ ("integer" | "number")) => {
            let n = if s["coerce"] == true
                && let Some(text) = v.as_str()
            {
                text.trim()
                    .parse::<f64>()
                    .context("Expected numeric value")?
            } else {
                v.as_f64().context("Expected number")?
            };
            ensure!(
                n.is_finite()
                    && n >= s["minimum"].as_f64().unwrap_or(f64::MIN)
                    && n <= s["maximum"].as_f64().unwrap_or(f64::MAX)
                    && s["exclusiveMinimum"].as_f64().is_none_or(|min| n > min),
                "Outside range"
            );
            if kind == "integer" {
                ensure!(
                    n.fract() == 0. && n.abs() <= 9007199254740991.,
                    "Expected integer"
                );
                json!(n as i64)
            } else {
                json!(n)
            }
        }
        Some("array") => {
            let Value::Array(items) = v else {
                anyhow::bail!("Expected array")
            };
            ensure!(
                items.len() as u64 >= s["minItems"].as_u64().unwrap_or(0)
                    && items.len() as u64 <= s["maxItems"].as_u64().unwrap_or(u64::MAX),
                "Invalid item count"
            );
            Value::Array(
                items
                    .into_iter()
                    .map(|item| parse(item, &s["items"]))
                    .collect::<Result<_>>()?,
            )
        }
        Some("object") => {
            let Value::Object(fields) = v else {
                anyhow::bail!("Expected object")
            };
            let mut result = serde_json::Map::new();
            for (name, item) in fields {
                let field = if let Some(f) = s["properties"].get(&name) {
                    f
                } else if s["additionalProperties"].is_object() {
                    &s["additionalProperties"]
                } else if s["additionalProperties"] == false {
                    anyhow::bail!("Unknown field: {name}")
                } else {
                    continue;
                };
                let name = if let Some(rule) = s.get("propertyNames") {
                    parse(json!(name), rule)?
                        .as_str()
                        .context("Invalid field name")?
                        .to_owned()
                } else {
                    name
                };
                let normalized = parse(item, field).with_context(|| format!("Invalid {name}"))?;
                result.insert(name, normalized);
            }
            for name in s["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                ensure!(result.contains_key(name), "Missing {name}");
            }
            Value::Object(result)
        }
        _ => anyhow::bail!("Invalid type"),
    };
    if let Some(allowed) = s["enum"].as_array() {
        ensure!(allowed.contains(&out), "Invalid option")
    }
    Ok(out)
}
pub fn memory_issues(body: &Value) -> Vec<Value> {
    const FIELDS: [&str; 17] = [
        "enabled",
        "maxTokens",
        "retentionDays",
        "strategy",
        "skillsEnabled",
        "embeddingSource",
        "embeddingProviderModel",
        "customBaseUrl",
        "customModelId",
        "transformersEnabled",
        "staticEnabled",
        "rerankEnabled",
        "rerankProviderModel",
        "vectorStore",
        "primaryBackend",
        "fallbackBackends",
        "backendConfigs",
    ];
    fn wrong_type(expected: &str, v: &Value) -> String {
        let actual = match v {
            Value::Null => "null",
            Value::Object(_) => "object",
            Value::Bool(_) => "boolean",
            Value::Array(_) => "array",
            Value::Number(_) => "number",
            Value::String(_) => "string",
        };
        format!("Invalid input: expected {expected}, received {actual}")
    }
    let Some(obj) = body.as_object() else {
        return vec![json!({"field":"","message":wrong_type("object",body)})];
    };
    let mut errors = vec![];
    for field in FIELDS {
        let Some(v) = obj.get(field) else { continue };
        let message = match field {
            "strategy" => {
                let allowed = ["recent", "semantic", "hybrid"];
                if !v.as_str().is_some_and(|s| allowed.contains(&s)) {
                    errors.push(choice(field, &allowed));
                }
                continue;
            }
            "embeddingSource" | "vectorStore" => {
                let allowed: &[&str] = if field == "embeddingSource" {
                    &["remote", "static", "transformers", "auto"]
                } else {
                    &["sqlite-vec", "qdrant", "auto"]
                };
                if !v.as_str().is_some_and(|s| allowed.contains(&s)) {
                    errors.push(choice(field, allowed));
                }
                continue;
            }
            "embeddingProviderModel" | "rerankProviderModel" | "primaryBackend" => {
                if v.is_string() || v.is_null() && field != "primaryBackend" {
                    continue;
                }
                wrong_type("string", v)
            }
            "customBaseUrl" | "customModelId" => {
                if v.is_null() {
                    continue;
                }
                if let Some(s) = v.as_str().map(str::trim) {
                    if s.encode_utf16().count() > 2048 {
                        "Too big: expected string to have <=2048 characters".into()
                    } else if field == "customBaseUrl"
                        && !s.is_empty()
                        && !url::Url::parse(s).is_ok_and(|u| {
                            matches!(u.scheme(), "http" | "https")
                                && u.username().is_empty()
                                && u.password().is_none()
                                && u.query().is_none()
                                && u.fragment().is_none()
                        })
                    {
                        "Custom embedding endpoint must be an HTTP(S) URL without credentials or query data".into()
                    } else {
                        continue;
                    }
                } else {
                    wrong_type("string", v)
                }
            }
            "fallbackBackends" => {
                if v.as_array().is_some_and(|a| a.iter().all(Value::is_string)) {
                    continue;
                }
                "Expected an array of backend names".into()
            }
            "backendConfigs" => {
                if v.as_object()
                    .is_some_and(|m| m.values().all(Value::is_object))
                {
                    continue;
                }
                "Expected backend settings objects".into()
            }
            "enabled"
            | "skillsEnabled"
            | "transformersEnabled"
            | "staticEnabled"
            | "rerankEnabled" => {
                if v.is_boolean() {
                    continue;
                } else {
                    wrong_type("boolean", v)
                }
            }
            _ => {
                let (lo, hi) = if field == "retentionDays" {
                    (1, 365)
                } else {
                    (0, 16000)
                };
                match v.as_f64() {
                    None => wrong_type("number", v),
                    Some(n) if n.fract() != 0. => wrong_type("int", v),
                    Some(n) if n < f64::from(lo) => {
                        format!("Too small: expected number to be >={lo}")
                    }
                    Some(n) if n > f64::from(hi) => {
                        format!("Too big: expected number to be <={hi}")
                    }
                    _ => continue,
                }
            }
        };
        errors.push(json!({"field":field,"message":message}));
    }
    let extras = obj
        .keys()
        .filter(|k| !FIELDS.contains(&k.as_str()))
        .map(|k| format!("{k:?}"))
        .collect::<Vec<_>>();
    if !extras.is_empty() {
        let suffix = if extras.len() == 1 { "" } else { "s" };
        errors.push(
            json!({"field":"","message":format!("Unrecognized key{suffix}: {}",extras.join(", "))}),
        );
    }
    errors
}
pub(crate) fn tier_defaults() -> Value {
    SCHEMAS["tierDefaults"].clone()
}
pub fn normalize(group: &str, body: Value) -> Result<Value> {
    let result = parse(body, SCHEMAS.get(group).context("Unknown schema")?)?;
    ensure!(
        result.as_object().is_some_and(|v| !v.is_empty()),
        "Nothing to update"
    );
    Ok(result)
}
#[test]
fn dashboard_rules() -> Result<()> {
    assert_eq!(
        memory_issues(&json!({"enabled":1,"strategy":"bad","retentionDays":366,"extra":true}))
            .len(),
        4
    );
    assert!(
        memory_issues(&json!({"enabled":true,"maxTokens":16000,"retentionDays":365})).is_empty()
    );
    for (group, body) in [
        ("combo-defaults", json!({"comboDefaults":{"maxRetries":11}})),
        (
            "combo-defaults",
            json!({"providerOverrides":{"p":{"timeoutMs":500}}}),
        ),
        ("system-prompt", json!({"prompt":"🙂".repeat(25001)})),
        ("task-routing", json!({"taskModelMap":{"made-up":"a"}})),
        ("thinking-budget", json!({"customBudget":"2.5"})),
        ("model-aliases:PUT", json!({"aliases":{"  ":"a"}})),
        (
            "provider-models",
            json!({"provider":"a","modelId":"test","supportedEndpoints":["wrong"]}),
        ),
    ] {
        assert!(normalize(group, body).is_err(), "{group}")
    }
    assert_eq!(
        normalize("model-aliases:POST", json!({"from":" a ","to":" b "}))?,
        json!({"from":"a","to":"b"})
    );
    assert_eq!(
        normalize("thinking-budget", json!({"customBudget":" 256 "}))?["customBudget"],
        256
    );
    assert_eq!(
        normalize(
            "combo-defaults",
            json!({"providerOverrides":{"a":{"timeoutMs":"2500"}}})
        )?["providerOverrides"]["a"]["timeoutMs"],
        2500
    );
    Ok(())
}

pub fn inference(endpoint: &str, body: &mut Value) -> Result<()> {
    let name = match endpoint {
        "audio/speech" => "speech",
        "music/generations" | "images/generations" | "videos/generations" => "generation",
        "embeddings" | "rerank" | "moderations" => endpoint,
        _ => return Ok(()),
    };
    *body = normalize(name, body.take())?;
    if endpoint == "videos/generations" {
        ensure!(
            body["prompt"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "Prompt is required"
        );
    }
    if endpoint == "moderations" {
        let input = &body["input"];
        ensure!(
            !input.is_null()
                && !input.as_str().is_some_and(|s| s.trim().is_empty())
                && !input.as_array().is_some_and(Vec::is_empty),
            "Missing input"
        );
    }
    Ok(())
}
#[test]
fn inference_constraints() -> Result<()> {
    let mut v =
        json!({"model":" m ","dimensions":"4","input":[[1,2],[3]],"extra":{"items":[true,null]}});
    inference("embeddings", &mut v)?;
    assert_eq!(
        v,
        json!({"model":"m","dimensions":4,"input":[[1,2],[3]],"extra":{"items":[true,null]}})
    );
    for mut v in [
        json!([]),
        json!([[]]),
        json!([1, -1]),
        json!(["ok", " "]),
        json!([1, "ok"]),
    ] {
        v = json!({"model":"m","input":v});
        assert!(inference("embeddings", &mut v).is_err());
    }
    Ok(())
}

// Match the dashboard's field-level validation errors without echoing user input.
pub fn string_issues(data: &Value, fields: &[&str]) -> Vec<Value> {
    fields.iter().filter_map(|key|{
        let reason=match data.get(*key){
            Some(Value::String(s)) if !s.trim().is_empty()=>return None,
            Some(Value::String(_))=>return Some(json!({"field":key,"message":"Too small: expected string to have >=1 characters"})),
            Some(Value::Array(_))=>"array",
            Some(Value::Object(_))=>"object",
            Some(Value::Number(_))=>"number",
            Some(Value::Bool(_))=>"boolean",
            Some(Value::Null)=>"null",
            None=>"undefined"
        };
        Some(json!({"field":key,"message":format!("Invalid input: expected string, received {reason}")}))
    }).collect()
}
pub fn choice(field: &str, allowed: &[&str]) -> Value {
    let choices = allowed
        .iter()
        .map(|s| format!("{s:?}"))
        .collect::<Vec<_>>()
        .join("|");
    json!({"field":field,"message":format!("Invalid option: expected one of {choices}")})
}
pub fn invalid(details: Vec<Value>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":{"message":"Invalid request","details":details}})),
    )
        .into_response()
}

pub(crate) fn kind(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

// Type and bound checks shared by the ordered Zod schema projections.
pub(crate) fn field(schema: &Value, value: Option<&Value>) -> Result<Value, String> {
    field_with_length(schema, value, |s| s.encode_utf16().count())
}

pub(crate) fn field_with_length(
    schema: &Value,
    value: Option<&Value>,
    length: fn(&str) -> usize,
) -> Result<Value, String> {
    let v = value.unwrap_or(&Value::Null);
    if let Some(options) = schema["enum"].as_array() {
        if !options.contains(v) {
            let names = options
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("|");
            return Err(format!("Invalid option: expected one of {names}"));
        }
        return Ok(v.clone());
    }
    let integer = schema["type"] == "integer";
    let expected = if integer {
        "number"
    } else {
        schema["type"].as_str().unwrap()
    };
    let received = kind(value);
    if expected != received || (integer && v.as_f64().is_some_and(|n| n.fract() != 0.)) {
        let expected = if integer && received == "number" {
            "int"
        } else {
            expected
        };
        return Err(format!(
            "Invalid input: expected {expected}, received {received}"
        ));
    }
    let (size, unit) = match v {
        Value::Array(a) => (a.len() as f64, " items"),
        Value::String(t) => (length(t) as f64, " characters"),
        _ => (v.as_f64().unwrap_or_default(), ""),
    };
    for k in [
        "minimum",
        "exclusiveMinimum",
        "minLength",
        "minItems",
        "maximum",
        "maxLength",
        "maxItems",
    ] {
        let Some(bound) = schema[k].as_i64() else {
            continue;
        };
        let inclusive = k != "exclusiveMinimum";
        let high = k.starts_with("max");
        let violated = if high {
            size > bound as f64
        } else {
            size < bound as f64 || (!inclusive && size == bound as f64)
        };
        if violated {
            let (label, sign) = if high {
                ("big", "<=")
            } else if inclusive {
                ("small", ">=")
            } else {
                ("small", ">")
            };
            let verb = if unit.is_empty() { "be" } else { "have" };
            return Err(format!(
                "Too {label}: expected {expected} to {verb} {sign}{bound}{unit}"
            ));
        }
    }
    if integer {
        return Ok(json!(size as i64));
    }
    Ok(v.clone())
}

pub(crate) fn valid_uuid(id: &str) -> bool {
    let Ok(uuid) = uuid::Uuid::parse_str(id) else {
        return false;
    };
    id.len() == 36
        && (uuid.is_nil()
            || uuid.is_max()
            || (uuid.get_variant() == uuid::Variant::RFC4122
                && (1..=8).contains(&uuid.get_version_num())))
}
