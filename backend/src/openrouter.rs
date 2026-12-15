// OpenRouter provider preferences are enforced on the final payload, before cache lookup.
use super::*;
use axum::{
    body::Bytes,
    http::{HeaderMap, Method},
};
use regex::Regex;
use std::sync::LazyLock;

const SETTING: &str = "openRouterRouting";
const UNAVAILABLE: &str = "OpenRouter routing policy is unavailable";
const INVALID: &str = "Invalid OpenRouter provider preferences";
const FORMATS: &[&str] = &[
    "int4", "int8", "fp4", "mxfp4", "nvfp4", "fp6", "fp8", "mxfp8", "fp16", "bf16", "fp32",
    "unknown",
];
const FAMILIES: &[&[&str]] = &[&["fp4", "mxfp4", "nvfp4"], &["fp8", "mxfp8"]];

fn formats(value: &Value) -> Option<Vec<&str>> {
    let mut out = vec![];
    for q in value.as_array()? {
        let name = q.as_str()?;
        if !FORMATS.contains(&name) {
            return None;
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn validate(mut value: Value) -> Option<Value> {
    if value.is_null() {
        return Some(value);
    }
    for (field, v) in value.as_object_mut()? {
        match field.as_str() {
            "quantizations" => *v = json!(formats(v)?),
            "zdr" | "allowVideoWithoutZdr" | "allowImageWithoutZdr" if v.is_boolean() => {}
            _ => return None,
        }
    }
    Some(value)
}
pub(crate) fn invalid_preferences() -> Response {
    failure(StatusCode::BAD_REQUEST, INVALID)
}
fn failure(status: StatusCode, message: &str) -> Response {
    let (kind, code) = match status {
        StatusCode::SERVICE_UNAVAILABLE => ("server_error", "service_unavailable"),
        StatusCode::INTERNAL_SERVER_ERROR => ("server_error", "internal_server_error"),
        _ => ("invalid_request_error", "bad_request"),
    };
    (
        status,
        Json(json!({"error":{"message":message,"type":kind,"code":code}})),
    )
        .into_response()
}
pub(crate) async fn settings(
    State(app): State<App>,
    headers: HeaderMap,
    method: Method,
    raw: Bytes,
) -> Response {
    let saving = method == Method::PUT;
    if saving && !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Administrator session required");
    }
    let input = if saving {
        let Ok(input) = serde_json::from_slice(&raw) else {
            return failure(StatusCode::BAD_REQUEST, "Invalid JSON body");
        };
        let Some(input) = validate(input) else {
            return failure(StatusCode::BAD_REQUEST, "Invalid OpenRouter routing policy");
        };
        Some(input)
    } else {
        None
    };
    let result = app
        .store
        .run(move |db| {
            if let Some(input) = input {
                native::put(db, "settings", SETTING, &input)?;
                Ok(input)
            } else {
                let saved = dashboard::values(db, "settings")?
                    .remove(SETTING)
                    .unwrap_or_default();
                validate(saved).ok_or_else(|| anyhow::anyhow!(UNAVAILABLE))
            }
        })
        .await;
    match result {
        Ok(v) => Json(v).into_response(),
        Err(_) if saving => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not save OpenRouter routing policy",
        ),
        Err(_) => failure(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE),
    }
}

fn expand<'a>(list: &[&'a str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    for &q in list {
        if let Some(family) = FAMILIES.iter().find(|f| f[0] == q) {
            out.extend_from_slice(family);
        } else {
            out.push(q);
        }
    }
    out
}
fn intersect<'a>(allowed: &[&'a str], requested: &[&str]) -> Vec<&'a str> {
    let requested = expand(requested);
    let mut out = vec![];
    for q in expand(allowed) {
        if requested.contains(&q) && !out.contains(&q) {
            out.push(q);
        }
    }
    for family in FAMILIES {
        if family.iter().all(|q| out.contains(q)) {
            out.retain(|q| !family[1..].contains(q));
        } else {
            out.retain(|q| *q != family[0]);
        }
    }
    out
}

fn undisclosed(model: &str) -> bool {
    static PROPRIETARY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^(anthropic/claude(-|$)|openai/(gpt-|chatgpt-|o[1-9](-|:|$)|text-embedding-)|google/gemini-|x-ai/grok-([3-9]([.:-]|$)|build-))"
    ).unwrap()
    });
    !model.contains("@preset/")
        && PROPRIETARY.is_match(model)
        && !model
            .strip_prefix("openai/gpt-oss")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', ':']))
}
fn hidden_precision(body: &Value) -> bool {
    let mut models = std::iter::once(&body["model"])
        .chain(body["models"].as_array().into_iter().flatten())
        .filter(|v| !v.is_null())
        .peekable();
    body["preset"].is_null()
        && models.peek().is_some()
        && models.all(|m| m.as_str().is_some_and(undisclosed))
}

fn enforce(body: &mut Value, policy: &Value, path: &str) -> Result<(), &'static str> {
    let mut prefs = if body["provider"].is_null() {
        json!({})
    } else {
        body["provider"].clone()
    };
    if !prefs.is_object() || !(prefs["zdr"].is_null() || prefs["zdr"].is_boolean()) {
        return Err(INVALID);
    }
    if !prefs["quantizations"].is_null() {
        prefs["quantizations"] = json!(formats(&prefs["quantizations"]).ok_or(INVALID)?);
    }
    if matches!(path, "images/generations" | "videos/generations") {
        let image = path == "images/generations";
        let exception = if image {
            "allowImageWithoutZdr"
        } else {
            "allowVideoWithoutZdr"
        };
        if prefs["zdr"] == true || (policy["zdr"] == true && policy[exception] != true) {
            return Err(if image {
                "ZDR enforcement for dedicated OpenRouter image requests is unverified. The ZDR requirement blocks this request."
            } else {
                "OpenRouter video generation is ineligible for ZDR. The ZDR requirement blocks this request."
            });
        }
        return Ok(());
    }
    if policy["zdr"] == true {
        prefs["zdr"] = true.into();
    }
    if !path.starts_with("audio/")
        && let Some(allowed) = formats(&policy["quantizations"])
        && !hidden_precision(body)
    {
        let selected = if let Some(requested) = formats(&prefs["quantizations"]) {
            intersect(&allowed, &requested)
        } else {
            allowed
        };
        if selected.is_empty() {
            return Err("OpenRouter request quantizations conflict with the routing policy");
        }
        prefs["quantizations"] = json!(selected);
    }
    if prefs.as_object().is_some_and(|obj| !obj.is_empty()) {
        body["provider"] = prefs;
    }
    Ok(())
}
pub(crate) fn apply(
    body: &mut Value,
    path: &str,
    preset: Option<&str>,
    saved: Option<&Value>,
) -> Option<Response> {
    let Some(policy) = validate(saved.cloned().unwrap_or_default()) else {
        return Some(failure(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE));
    };
    if matches!(path, "chat/completions" | "responses" | "messages")
        && body.get("preset").is_none()
        && let Some(preset) = preset
    {
        body["preset"] = preset.into();
    }
    enforce(body, &policy, path)
        .err()
        .map(|msg| failure(StatusCode::BAD_REQUEST, msg))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn format_families_and_proprietary_precision() {
        assert_eq!(
            intersect(&["fp4", "fp8"], &["mxfp4", "fp8"]),
            ["mxfp4", "fp8"]
        );
        assert_eq!(intersect(&["fp4"], &["mxfp4", "nvfp4"]), ["mxfp4", "nvfp4"]);
        for m in [
            "google/gemini-2",
            "openai/gpt-4o",
            "x-ai/grok-3.1",
            "openai/o3:free",
            "anthropic/claude-4",
        ] {
            assert!(hidden_precision(&json!({"model":m})));
            assert!(!hidden_precision(&json!({"model":m,"preset":"p"})));
            assert!(!hidden_precision(
                &json!({"model":m,"models":["openai/gpt-oss-120b"]})
            ));
        }
    }
}
