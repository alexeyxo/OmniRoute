use super::*;

fn one_of(schema: &Value, v: &Value) -> bool {
    if let Some(choices) = schema["anyOf"].as_array() {
        return choices.iter().any(|s| one_of(s, v));
    }
    schema.get("const") == Some(v)
}
fn issue(s: &Value, v: &Value) -> Option<String> {
    if s.get("anyOf").is_some() {
        return (!one_of(s, v)).then(|| "Invalid input".to_owned());
    }
    let expected = s["type"].as_str()?;
    let received = match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    if expected == "integer" && v.as_f64().is_some_and(|n| n.fract() != 0.0) {
        return Some("Invalid input: expected int, received number".into());
    }
    let expected = if expected == "integer" {
        "number"
    } else {
        expected
    };
    if expected != received {
        return Some(format!(
            "Invalid input: expected {expected}, received {received}"
        ));
    }
    let n = v.as_f64()?;
    if let Some(step) = s["multipleOf"].as_f64()
        && n % step != 0.0
    {
        return Some(format!("Invalid number: must be a multiple of {step}"));
    }
    if let Some(min) = s["minimum"].as_f64()
        && n < min
    {
        return Some(format!("Too small: expected number to be >={min}"));
    }
    if let Some(min) = s["exclusiveMinimum"].as_f64()
        && n <= min
    {
        return Some(format!("Too small: expected number to be >{min}"));
    }
    if let Some(max) = s["maximum"].as_f64()
        && n > max
    {
        return Some(format!("Too big: expected number to be <={max}"));
    }
    None
}
pub(super) fn patch(v: Value) -> Result<Value, Vec<Value>> {
    let mut cleaned = json!({});
    let mut errors = Vec::new();
    let object = json!({"type":"object"});
    let Some(data) = v.as_object() else {
        return Err(vec![json!({"field":"","message":issue(&object,&v)})]);
    };
    for section in [
        "logs",
        "backup",
        "cache",
        "retention",
        "aggregation",
        "optimization",
    ] {
        let Some(fields) = data.get(section) else {
            continue;
        };
        if !fields.is_object() {
            errors.push(json!({"field":section,"message":issue(&object,fields)}));
            continue;
        }
        cleaned[section] = json!({});
        for (key, schema) in CONFIG["schemas"][section].as_object().unwrap() {
            let Some(value) = fields.get(key) else {
                continue;
            };
            if let Some(message) = issue(schema, value) {
                errors.push(json!({"field":format!("{section}.{key}"),"message":message}));
            } else {
                cleaned[section][key] = if let Some(n) = value.as_f64() {
                    json!(n as i64)
                } else {
                    value.clone()
                };
            }
        }
    }
    let extra: Vec<_> = data
        .keys()
        .filter(|k| CONFIG["schemas"].get(k).is_none())
        .collect();
    if !extra.is_empty() {
        let kind = if extra.len() == 1 { "key" } else { "keys" };
        let names = extra
            .iter()
            .map(|k| format!("{k:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        errors.push(
            json!({"field":"","keys":extra,"message":format!("Unrecognized {kind}: {names}")}),
        );
    }
    if errors.is_empty() {
        Ok(cleaned)
    } else {
        Err(errors)
    }
}
