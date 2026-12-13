use super::*;

fn field(schema: &Value, v: &Value) -> Result<Value, String> {
    if let Some(choices) = schema["anyOf"].as_array() {
        if choices[1]["type"] == "null" {
            if v.is_null() {
                return Ok(Value::Null);
            }
            return field(&choices[0], v);
        }
        return choices
            .iter()
            .find_map(|s| field(s, v).ok())
            .ok_or("Invalid input".into());
    }
    if let Some(expected) = schema.get("const") {
        return if v == expected {
            Ok(v.clone())
        } else {
            Err("Invalid input".into())
        };
    }
    let input = if schema["type"] == "integer" {
        let n = match v {
            Value::Bool(b) => Some(u8::from(*b) as f64),
            Value::Null => Some(0.),
            Value::String(t) if t.trim().is_empty() => Some(0.),
            Value::String(t) => t.trim().parse().ok(),
            _ => v.as_f64(),
        };
        json!(
            n.filter(|n| n.is_finite())
                .ok_or("Invalid input: expected number, received NaN")?
        )
    } else if schema["type"] == "string" && schema.get("enum").is_none() && v.is_string() {
        json!(v.as_str().unwrap().trim())
    } else {
        v.clone()
    };
    validation::field(schema, Some(&input))
}
fn issue(name: &str, message: &str) -> Value {
    json!({"field":name,"message":message})
}
pub(crate) fn conditions(v: &Value) -> Vec<Value> {
    let mut errors = vec![];
    for (k, kind, name) in [
        ("scope", "apiKey", "apiKeyId"),
        ("scope", "combo", "comboId"),
        ("scope", "model", "modelPattern"),
        ("scope", "connection", "connectionId"),
    ] {
        if v[k] == kind && v[name].is_null() {
            errors.push(issue(name, &format!("{name} is required")))
        }
    }
    if v["scope"] == "connection" && v["targetKind"] != "keep" {
        errors.push(issue(
            "targetKind",
            "Connection rules cannot reroute models",
        ))
    }
    if v["effortMode"] != "inherit" && v["targetEffort"].is_null() {
        errors.push(issue("targetEffort", "targetEffort is required"))
    }
    for (k, kind, name) in [
        ("targetKind", "model", "targetModel"),
        ("targetKind", "combo", "targetComboId"),
        ("budgetAction", "set", "budgetTokens"),
    ] {
        if v[k] == kind && v[name].is_null() {
            errors.push(issue(name, &format!("{name} is required")))
        }
    }
    if v["targetEffort"] == "none" && v["budgetAction"] == "set" {
        errors.push(issue(
            "budgetAction",
            "A none effort cannot set a thinking budget",
        ))
    }
    errors
}
pub(super) fn parse(
    bytes: &[u8],
    old: Option<&Value>,
    simulate: bool,
) -> Result<Value, Vec<Value>> {
    let input: Value =
        serde_json::from_slice(bytes).map_err(|_| vec![issue("body", "Invalid JSON body")])?;
    if !input.is_object() {
        let msg = validation::field(&json!({"type":"object"}), Some(&input)).unwrap_err();
        return Err(vec![issue("", &msg)]);
    }
    let spec = &SPEC[if simulate { "simulate" } else { "create" }];
    let mut result = old.cloned().unwrap_or_else(|| json!({}));
    let mut changed = false;
    let mut errors = vec![];
    for pair in spec.as_array().unwrap() {
        let name = pair[0].as_str().unwrap();
        let schema = &pair[1];
        let Some(v) = input.get(name) else {
            if old.is_some() {
                continue;
            }
            if let Some(default) = schema.get("default") {
                result[name] = default.clone()
            } else if matches!(name, "name" | "scope" | "model") {
                errors.push(issue(name, &validation::field(schema, None).unwrap_err()));
            } else {
                result[name] = Value::Null
            }
            continue;
        };
        changed = true;
        match field(schema, v) {
            Err(message) => errors.push(issue(name, &message)),
            Ok(Value::Array(items)) => {
                let mut out = vec![];
                for (index, item) in items.iter().enumerate() {
                    match field(&schema["items"], item) {
                        Ok(tag) => out.push(tag),
                        Err(e) => errors.push(issue(&format!("{name}.{index}"), &e)),
                    }
                }
                result[name] = Value::Array(out);
            }
            Ok(v) => result[name] = v,
        }
    }
    if old.is_some() && !changed {
        errors.push(issue("", "No fields to update"))
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    if !simulate {
        let errors = conditions(&result);
        if !errors.is_empty() {
            return Err(if old.is_some() { vec![] } else { errors });
        }
        for (k, scope) in [
            ("apiKeyId", "apiKey"),
            ("comboId", "combo"),
            ("connectionId", "connection"),
        ] {
            if result["scope"] != scope {
                result[k] = Value::Null
            }
        }
        if result["scope"] != "model" && result["scope"] != "apiKey" {
            result["modelPattern"] = Value::Null
        }
        if result["targetKind"] != "model" {
            result["targetModel"] = Value::Null
        }
        if result["targetKind"] != "combo" {
            result["targetComboId"] = Value::Null
        }
        if result["targetEffort"] == "none" {
            result["budgetAction"] = json!("remove")
        }
        if result["effortMode"] == "inherit" {
            result["targetEffort"] = Value::Null
        }
        if result["budgetAction"] != "set" {
            result["budgetTokens"] = Value::Null
        }
    }
    result["requestTags"] = json!(tags(&result["requestTags"]));
    Ok(result)
}
