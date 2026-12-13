use super::*;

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
    let checked = validation::field(schema, value)?;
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
    Ok(checked)
}
pub(super) fn body(schema: &str, v: &Value) -> Result<Value, String> {
    parse(&SPEC[schema], Some(v))
}
