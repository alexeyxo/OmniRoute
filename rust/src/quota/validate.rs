use super::*;

fn kind(v: Option<&Value>) -> &'static str {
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

// The public validation error is the first issue in the schema's declaration order.
// Build a fresh object to strip unknown fields before writing or auditing it.
fn parse(schema: &Value, value: Option<&Value>) -> Result<Value, String> {
    if value.is_none() && !schema["default"].is_null() {
        return Ok(schema["default"].clone());
    }
    let v = value.unwrap_or(&Value::Null);
    if schema["anyOf"].is_array() {
        if v.is_null() {
            return Ok(Value::Null);
        }
        let result = parse(&schema["anyOf"][0], value)?;
        if let Some(t) = result.as_str()
            && !chrono_tz::TZ_VARIANTS
                .iter()
                .any(|tz| tz.name().eq_ignore_ascii_case(t))
        {
            return Err("unknown IANA time zone".into());
        }
        return Ok(result);
    }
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
        Value::String(t) => (t.encode_utf16().count() as f64, " characters"),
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
    if let Some(fields) = schema["fields"].as_array() {
        let mut result = json!({});
        for f in fields {
            let key = f[0].as_str().unwrap();
            if f[1] == false && v.get(key).is_none() && f[2]["default"].is_null() {
                continue;
            }
            result[key] = parse(&f[2], v.get(key))?;
        }
        if result.get("budgetValue").is_some() != result.get("budgetUnit").is_some() {
            return Err("budgetValue and budgetUnit must be set together".into());
        }
        if let Some(ids) = result["connectionIds"].as_array()
            && result.get("connectionId").is_some()
            && !ids.contains(&result["connectionId"])
        {
            return Err("primary connectionId must be one of connectionIds".into());
        }
        return Ok(result);
    }
    if let Some(list) = v.as_array() {
        return list
            .iter()
            .map(|item| parse(&schema["items"], Some(item)))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array);
    }
    if integer {
        return Ok(json!(size as i64));
    }
    Ok(v.clone())
}
pub(super) fn body(schema: &str, v: &Value) -> Result<Value, String> {
    parse(&SPEC[schema], Some(v))
}
