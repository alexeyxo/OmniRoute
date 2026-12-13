use super::*;
use std::collections::HashMap;

fn schema(id: &Value) -> &'static Value {
    &SPEC["defs"][id.as_u64().unwrap() as usize]
}
fn path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.into()
    } else {
        format!("{parent}.{name}")
    }
}
pub(super) fn detail(field: &str, message: &str) -> Value {
    json!({"field":field,"message":message})
}

fn visit(id: &Value, input: &Value, key: &str, issues: &mut Vec<Value>) -> Value {
    let s = schema(id);
    if let Some(choices) = s["anyOf"].as_array() {
        for choice in choices {
            let mut local = Vec::new();
            let value = visit(choice, input, key, &mut local);
            if local.is_empty() {
                return value;
            }
        }
        issues.push(detail(key, "Invalid input"));
        return Value::Null;
    }
    if s["type"] == "null" && input.is_null() {
        return Value::Null;
    }
    if let Some(expected) = s.get("const") {
        if input != expected {
            issues.push(detail(key, &format!("Invalid input: expected {expected}")))
        }
        return input.clone();
    }
    if s.get("type").is_none() {
        return input.clone();
    }
    if s["type"] == "object"
        && let Some(obj) = input.as_object()
    {
        let mut out = json!({});
        let fields = s["properties"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        for pair in fields {
            let k = pair[0].as_str().unwrap();
            let child = path(key, k);
            let spec = schema(&pair[1]);
            if let Some(value) = obj.get(k) {
                out[k] = visit(&pair[1], value, &child, issues)
            } else if let Some(default) = spec.get("default") {
                out[k] = default.clone()
            } else if s["required"]
                .as_array()
                .is_some_and(|r| r.contains(&pair[0]))
            {
                let message = validation::field(spec, None)
                    .err()
                    .unwrap_or_else(|| "Invalid input".into());
                issues.push(detail(&child, &message))
            }
        }
        let mut extra = vec![];
        for (k, v) in obj {
            if fields.iter().any(|f| f[0] == *k) {
                continue;
            }
            let rule = &s["additionalProperties"];
            if rule == false {
                extra.push(k.clone())
            } else if rule.is_number() {
                let mut name = k.as_str();
                if key == "decision.descriptions" {
                    name = k.trim();
                    if name.is_empty() || name.chars().count() > 300 {
                        issues.push(detail(&path(key, k), "Invalid key in record"));
                        continue;
                    }
                }
                out[name] = visit(rule, v, &path(key, k), issues)
            } else if rule == true {
                out[k] = v.clone()
            }
        }
        if !extra.is_empty() {
            let mut issue = detail(
                key,
                &format!(
                    "Unrecognized key{}: {}",
                    if extra.len() == 1 { "" } else { "s" },
                    extra
                        .iter()
                        .map(|s| format!("\"{s}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
            issue["keys"] = json!(extra);
            issues.push(issue);
        }
        if key == "decision.descriptions" && out.as_object().unwrap().len() > 50 {
            issues.push(detail(key, "At most 50 model descriptions"));
        }
        return out;
    }
    let mut value = input.clone();
    if let Some(text) = input.as_str() {
        if s["trim"] == true {
            value = json!(text.trim())
        }
        if s["coerce"] == true
            && let Ok(n) = text.trim().parse::<f64>()
        {
            value = json!(n)
        }
    }
    if let Some(items) = input.as_array()
        && s["type"] == "array"
    {
        value = Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(i, v)| visit(&s["items"], v, &path(key, &i.to_string()), issues))
                .collect(),
        );
    }
    if key == "decision.baseUrl"
        && let Some(raw) = value.as_str()
        && preview::base_url(raw).is_none()
    {
        issues.push(detail(
            key,
            "baseUrl must be an http(s) URL without credentials, query or fragment",
        ));
    }
    if key.starts_with("decision.") && s["coerce"] == true && !value.is_number() {
        value = match &value {
            Value::Null => json!(0),
            Value::Bool(b) => json!(*b as i32),
            Value::String(t) if t.is_empty() => json!(0),
            _ => {
                issues.push(detail(key, "Invalid input: expected number, received NaN"));
                return Value::Null;
            }
        };
    }
    // Zod length checks in this release count Unicode code points.
    match validation::field_with_length(s, Some(&value), |v| v.chars().count()) {
        Ok(v) => {
            if let (Some(pattern), Some(text)) = (s["pattern"].as_str(), v.as_str()) {
                static EXPRESSIONS: LazyLock<HashMap<String, regex::Regex>> = LazyLock::new(|| {
                    SPEC["defs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|def| def["pattern"].as_str())
                        .map(|p| (p.into(), regex::Regex::new(p).unwrap()))
                        .collect()
                });
                if !EXPRESSIONS[pattern].is_match(text) {
                    let msg = match key {
                        "name" => {
                            "Name can only contain letters, numbers, spaces, -, _, /, ., [ and ]."
                        }
                        "dimensions" => "dimensions must be a positive integer string",
                        _ => "Invalid time format",
                    };
                    issues.push(detail(key, msg))
                }
            }
            v
        }
        Err(e) => {
            issues.push(detail(key, &e));
            Value::Null
        }
    }
}

pub(super) fn reserved(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "auto" || lower.starts_with("auto/")
}
pub(super) const RESERVED: &str =
    "auto and names starting with auto/ are reserved for the built-in automatic routes";
pub(super) const QUOTA: &str = "Quota-only combo references require nestedComboMode execute";
pub(super) fn quota(v: &Value) -> bool {
    (v["strategy"].is_null() || v["strategy"] == "priority")
        && v["config"]["nestedComboMode"] != "execute"
        && items(&v["models"])
            .iter()
            .any(|m| m["kind"] == "combo-ref" && m["fallbackOnlyOnQuotaExhaustion"] == true)
}
pub(super) fn parse(kind: &str, body: &Value) -> Result<Value, Vec<Value>> {
    let mut issues = vec![];
    let data = visit(&SPEC["schemas"][kind], body, "", &mut issues);
    for err in &mut issues {
        if kind != "preview" {
            err.as_object_mut().unwrap().remove("keys");
        }
        if err["message"]
            .as_str()
            .is_some_and(|s| s.starts_with("Too small"))
        {
            match err["field"].as_str() {
                Some("models") => {
                    err["message"] = json!(if kind == "update" {
                        "an update cannot remove every model from a combo"
                    } else {
                        "a combo requires at least one model"
                    })
                }
                Some("name") => {
                    err["message"] = json!(if kind == "duplicate" {
                        r#"Missing required field: "name" (e.g. auto/best-coding)"#
                    } else {
                        "Name is required"
                    })
                }
                _ => {}
            }
        }
    }
    if kind == "create" && data["name"].as_str().is_some_and(reserved) {
        issues.push(detail("name", RESERVED))
    }
    if kind == "create" && quota(&data) {
        issues.push(detail("config.nestedComboMode", QUOTA))
    }
    if kind == "update"
        && issues.is_empty()
        && data
            .as_object()
            .is_some_and(|obj| obj.keys().all(|k| k == "overrideAllowedProviders"))
    {
        issues.push(detail("", "No valid fields to update"))
    }
    if issues.is_empty() {
        Ok(data)
    } else {
        Err(issues)
    }
}
