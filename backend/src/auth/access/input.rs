use super::*;

#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) enum Kind {
    Cli,
    Connect,
    Relay,
    Patch,
}
const SMALL: &str = "Too small: expected string to have >=1 characters";
fn invalid(errors: &mut Vec<Value>, field: &str, message: &str) {
    errors.push(json!({"field":field,"message":message}));
}
fn wrong(errors: &mut Vec<Value>, field: &str, kind: &str, v: Option<&Value>) {
    invalid(
        errors,
        field,
        &format!("Invalid input: expected {kind}, received {}", mfa::kind(v)),
    )
}

pub(super) fn parse(raw: &[u8], kind: Kind) -> Result<Value, Box<Response>> {
    let data: Value = serde_json::from_slice(raw)
        .map_err(|_| Box::new(error_json(StatusCode::BAD_REQUEST, "Invalid JSON body")))?;
    let mut errors = Vec::new();
    let mut out = json!({});
    let cli = matches!(kind, Kind::Cli | Kind::Connect);
    let keys: &[&str] = match kind {
        Kind::Connect => &["password", "name", "scope", "expiresInDays", "totp"],
        Kind::Cli => &["name", "scope", "expiresInDays"],
        Kind::Relay => &[
            "name",
            "description",
            "comboId",
            "allowedModels",
            "maxTokensPerRequest",
            "maxRequestsPerMinute",
            "maxRequestsPerDay",
            "maxCostPerDay",
            "expiresAt",
            "metadata",
        ],
        Kind::Patch => &[
            "enabled",
            "name",
            "description",
            "comboId",
            "allowedModels",
            "maxTokensPerRequest",
            "maxRequestsPerMinute",
            "maxRequestsPerDay",
            "maxCostPerDay",
        ],
    };
    if !data.is_object() {
        wrong(&mut errors, "", "object", Some(&data));
    } else {
        for &field in keys {
            let Some(value) = data.get(field) else {
                if field == "password" || field == "name" && matches!(kind, Kind::Cli | Kind::Relay)
                {
                    wrong(&mut errors, field, "string", None);
                }
                continue;
            };
            let bad = |e: &mut Vec<Value>, name: &str| wrong(e, field, name, Some(value));
            match field {
                "scope" => {
                    if !matches!(value.as_str(), Some("read" | "write" | "admin")) {
                        invalid(
                            &mut errors,
                            field,
                            r#"Invalid option: expected one of "read"|"write"|"admin""#,
                        );
                    }
                }
                "password" | "name" | "description" | "comboId" | "totp" => {
                    let Some(text) = value.as_str() else {
                        bad(&mut errors, "string");
                        continue;
                    };
                    let text = if matches!(field, "password" | "description")
                        || field == "name" && kind == Kind::Connect
                    {
                        text
                    } else {
                        text.trim()
                    };
                    let max = match field {
                        "name" if cli => 100,
                        "totp" => 64,
                        _ => usize::MAX,
                    };
                    if text.is_empty() && field != "description" {
                        invalid(
                            &mut errors,
                            field,
                            if field == "name" && kind == Kind::Relay {
                                "name is required"
                            } else {
                                SMALL
                            },
                        );
                    } else if text.encode_utf16().count() > max {
                        invalid(
                            &mut errors,
                            field,
                            &format!("Too big: expected string to have <={max} characters"),
                        );
                    }
                    out[field] = json!(text);
                    continue;
                }
                "allowedModels" => {
                    let Some(items) = value.as_array() else {
                        bad(&mut errors, "array");
                        continue;
                    };
                    let mut models = vec![];
                    for (i, item) in items.iter().enumerate() {
                        let path = format!("allowedModels.{i}");
                        match item.as_str().map(str::trim) {
                            None => wrong(&mut errors, &path, "string", Some(item)),
                            Some("") => invalid(&mut errors, &path, SMALL),
                            Some(s) => models.push(s),
                        }
                    }
                    out[field] = json!(models);
                    continue;
                }
                "metadata" => {
                    if !value.is_object() {
                        bad(&mut errors, "record")
                    }
                }
                "enabled" => {
                    if !value.is_boolean() {
                        bad(&mut errors, "boolean")
                    }
                }
                "maxCostPerDay" => match value.as_f64() {
                    Some(n) if n < 0.0 => {
                        invalid(&mut errors, field, "Too small: expected number to be >=0")
                    }
                    Some(_) => {}
                    None => bad(&mut errors, "number"),
                },
                _ => {
                    let Some(n) = value.as_f64() else {
                        bad(&mut errors, "number");
                        continue;
                    };
                    if n.fract() != 0.0 {
                        bad(&mut errors, "int");
                    } else if n <= 0.0 {
                        invalid(&mut errors, field, "Too small: expected number to be >0");
                    } else if n > 9_007_199_254_740_991.0 {
                        invalid(
                            &mut errors,
                            field,
                            "Too big: expected int to be <=9007199254740991",
                        );
                    } else if field == "expiresInDays" && n > 3650.0 {
                        invalid(&mut errors, field, "Too big: expected number to be <=3650");
                    }
                    out[field] = json!(n as i64);
                    continue;
                }
            }
            out[field] = value.clone();
        }
        if kind == Kind::Patch && out.as_object().unwrap().is_empty() && errors.is_empty() {
            invalid(&mut errors, "", "At least one update field is required");
        }
    }
    if !errors.is_empty() {
        return Err(Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"message":"Invalid request","details":errors}})),
            )
                .into_response(),
        ));
    }
    Ok(out)
}
