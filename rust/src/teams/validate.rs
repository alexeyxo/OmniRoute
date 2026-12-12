use super::*;
fn wrong(expected: &str, value: Option<&Value>) -> String {
    let kind = match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::String(_)) => "string",
        Some(Value::Number(_)) => "number",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    };
    format!("Invalid input: expected {expected}, received {kind}")
}
pub(super) fn assignment(body: &Value) -> Result<&str, String> {
    if !body.is_object() {
        return Err(wrong("object", Some(body)));
    }
    for field in ["apiKeyId", "expectedTeamId"] {
        if field == "expectedTeamId" && body[field].is_null() {
            continue;
        }
        let s = body[field]
            .as_str()
            .ok_or_else(|| wrong("string", body.get(field)))?;
        if !Uuid::try_parse(s).is_ok_and(|id| {
            id.to_string().eq_ignore_ascii_case(s)
                && (id.is_nil()
                    || id.is_max()
                    || (id.get_variant() == uuid::Variant::RFC4122
                        && (1..=8).contains(&id.get_version_num())))
        }) {
            return Err("Invalid UUID".into());
        }
    }
    Ok(body["apiKeyId"].as_str().unwrap())
}
pub(super) fn change(body: &mut Value, new: bool) -> Result<(), String> {
    if !body.is_object() {
        return Err(wrong("object", Some(body)));
    }
    for (field, size) in [("name", 200), ("description", 2000)] {
        if body.get(field).is_none() && (!new || field != "name") {
            continue;
        }
        let text = body[field]
            .as_str()
            .ok_or_else(|| wrong("string", body.get(field)))?
            .trim();
        if field == "name" && text.is_empty() {
            return Err("Too small: expected string to have >=1 characters".into());
        }
        if text.encode_utf16().count() > size {
            return Err(format!(
                "Too big: expected string to have <={size} characters"
            ));
        }
    }
    if !body["maxBudgetUsd"].is_null() {
        let amount = match &body["maxBudgetUsd"] {
            Value::Bool(v) => Some(if *v { 1.0 } else { 0.0 }),
            Value::String(s) if s.trim().is_empty() => Some(0.0),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            v => v.as_f64(),
        }
        .filter(|n| n.is_finite())
        .ok_or("Invalid input: expected number, received NaN")?;
        if amount <= 0.0 {
            return Err("Too small: expected number to be >0".into());
        }
        body["maxBudgetUsd"] = json!(amount);
    }
    if !body["budgetDuration"].is_null()
        && !matches!(body["budgetDuration"].as_str(), Some("1d" | "7d" | "30d"))
    {
        return Err("Invalid option: expected one of \"1d\"|\"7d\"|\"30d\"".into());
    }
    let pair = ["maxBudgetUsd", "budgetDuration"];
    let configured = pair.iter().filter(|k| !body[**k].is_null()).count();
    let clearing = pair
        .iter()
        .filter(|k| body.get(**k) == Some(&Value::Null))
        .count();
    if (new && configured == 1) || (!new && clearing == 1) {
        return Err(
            "maxBudgetUsd and budgetDuration must be configured or cleared together".into(),
        );
    }
    if !new
        && configured + clearing == 0
        && body.get("name").is_none()
        && body.get("description").is_none()
    {
        return Err("At least one update field is required".into());
    }
    Ok(())
}
