use super::*;
use serde::Serialize;

// The JSON catalog exposes schema diagnostics as a pretty-printed string.
// Keep issue fields and the paths of nested rule arrays in declaration order.
#[derive(Serialize, Default)]
struct Issue {
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    values: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keys: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minimum: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    maximum: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inclusive: Option<bool>,
    path: Vec<Value>,
    message: String,
}

fn field(rule: &Value, value: Option<&Value>, path: &[Value], out: &mut Vec<Issue>) {
    let mut problem = Issue {
        path: path.to_vec(),
        ..Default::default()
    };
    if let Some(constant) = rule.get("const") {
        if !value.is_some_and(|v| v == constant || v.as_f64() == constant.as_f64()) {
            problem.code = "invalid_value";
            problem.message = format!("Invalid input: expected {constant}");
            problem.values = Some(json!([constant]));
            out.push(problem)
        }
        return;
    }
    // Zod measures string bounds in Unicode code points.
    if let Err(message) = validation::field_with_length(rule, value, |s| s.chars().count()) {
        problem.message = message;
        let kind = string(&rule["type"]);
        if rule["enum"].is_array() {
            problem.code = "invalid_value";
            problem.values = Some(rule["enum"].clone());
        } else if problem.message.starts_with("Too ") {
            let small = problem.message.starts_with("Too small");
            problem.code = if small { "too_small" } else { "too_big" };
            problem.origin = Some(if kind == "integer" { "number" } else { kind }.to_string());
            problem.inclusive = Some(!small || rule.get("exclusiveMinimum").is_none());
            if small {
                problem.minimum = ["exclusiveMinimum", "minimum", "minItems", "minLength"]
                    .iter()
                    .find_map(|k| rule[*k].as_i64())
            } else {
                problem.maximum = ["maximum", "maxItems", "maxLength"]
                    .iter()
                    .find_map(|k| rule[*k].as_i64())
            }
        } else {
            problem.code = "invalid_type";
            problem.expected = Some(
                if kind == "integer" {
                    if value.is_some_and(Value::is_number) {
                        problem.format = Some("safeint");
                        "int"
                    } else {
                        "number"
                    }
                } else {
                    kind
                }
                .into(),
            );
        }
        out.push(problem);
        return;
    }
    let Some(value) = value else { return };
    let mut child = path.to_vec();
    if let Some(obj) = value.as_object() {
        let other = &rule["additionalProperties"];
        if other.is_object() {
            for (name, v) in obj {
                child.push(json!(name));
                if name.is_empty() {
                    out.push(Issue {
                        path: child.clone(),
                        code: "invalid_key",
                        message: "Invalid key in record".into(),
                        ..Default::default()
                    });
                }
                field(other, Some(v), &child, out);
                child.pop();
            }
            return;
        }
        for key in entries(&rule["order"]) {
            let name = string(key);
            if obj.contains_key(name) || entries(&rule["required"]).contains(key) {
                child.push(key.clone());
                field(&rule["properties"][name], obj.get(name), &child, out);
                child.pop();
            }
        }
        if other == false {
            let unknown: Vec<_> = obj
                .keys()
                .filter(|k| rule["properties"].get(*k).is_none())
                .cloned()
                .collect();
            if !unknown.is_empty() {
                let suffix = if unknown.len() == 1 { "" } else { "s" };
                let names = unknown
                    .iter()
                    .map(|k| json!(k).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                problem.code = "unrecognized_keys";
                problem.keys = Some(unknown);
                problem.message = format!("Unrecognized key{suffix}: {names}");
                out.push(problem)
            }
        }
    } else if let Some(list) = value.as_array() {
        for (i, v) in list.iter().enumerate() {
            child.push(json!(i));
            field(&rule["items"], Some(v), &child, out);
            child.pop();
        }
    }
}

pub(super) fn toml(value: &Value) -> Result<(), String> {
    let mut out = vec![];
    field(&RTK["toml"], Some(value), &[], &mut out);
    if let Some(issue) = out.first() {
        let path = if issue.path.is_empty() {
            "document".into()
        } else {
            issue
                .path
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect::<Vec<_>>()
                .join(".")
        };
        return Err(format!("{path}: {}", issue.message));
    }
    Ok(())
}

#[derive(Serialize)]
struct InvalidUnion {
    code: &'static str,
    errors: Vec<Vec<Issue>>,
    path: Vec<Value>,
    message: &'static str,
}

pub(super) fn json(entry: &Value) -> Result<(), String> {
    let mut errors = vec![];
    for schema in entries(&RTK["json"]["anyOf"]) {
        let mut issues = vec![];
        field(schema, Some(entry), &[], &mut issues);
        if issues.is_empty() {
            return Ok(());
        }
        errors.push(issues)
    }
    let mut branches = errors.iter().filter(|issues| {
        issues
            .iter()
            .all(|i| matches!(i.code, "too_big" | "too_small"))
    });
    if let Some(branch) = branches.next()
        && branches.next().is_none()
    {
        return Err(serde_json::to_string_pretty(branch).unwrap());
    }
    Err(serde_json::to_string_pretty(&[InvalidUnion {
        code: "invalid_union",
        errors,
        path: vec![],
        message: "Invalid input",
    }])
    .unwrap())
}

#[derive(serde::Deserialize)]
struct ConfigKeys {
    config: Keys,
}

pub(super) fn preview(body: &Value, raw: &[u8]) -> Vec<Value> {
    let mut issues = vec![];
    field(&RTK["preview"], Some(body), &[], &mut issues);
    issues
        .into_iter()
        .map(|mut issue| {
            let path = issue
                .path
                .iter()
                .map(|p| {
                    p.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| p.to_string())
                })
                .collect::<Vec<_>>()
                .join(".");
            if let Some(keys) = issue.keys.as_mut()
                && keys.len() > 1
            {
                let order = if path == "config" {
                    serde_json::from_slice::<ConfigKeys>(raw)
                        .ok()
                        .map(|v| v.config)
                } else {
                    serde_json::from_slice::<Keys>(raw).ok()
                };
                if let Some(Keys(mut order)) = order {
                    let allowed = &RTK["preview"]["properties"];
                    let allowed = if path == "config" {
                        &allowed["config"]["properties"]
                    } else {
                        allowed
                    };
                    order.retain(|k| allowed.get(k).is_none());
                    *keys = order;
                    let names = keys
                        .iter()
                        .map(|k| json!(k).to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    issue.message = format!("Unrecognized keys: {names}");
                }
            }
            let mut detail = json!({"field":path,"message":issue.message});
            if let Some(keys) = issue.keys {
                detail["keys"] = json!(keys)
            }
            detail
        })
        .collect()
}

pub(in crate::compression) fn issues(schema: &Value, body: &Value) -> Value {
    let mut out = vec![];
    field(schema, Some(body), &[], &mut out);
    json!(out)
}
