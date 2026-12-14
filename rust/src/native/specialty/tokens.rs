use super::*;
use tiktoken_rs::{cl100k_base_singleton, o200k_base_singleton};
fn estimate(body: Value) -> usize {
    let model = string(&body["model"]).to_ascii_lowercase();
    let codex = matches!(
        string(&body["provider"]).to_ascii_lowercase().as_str(),
        "codex" | "cx"
    ) || model.contains("codex")
        || model.starts_with("cx/");
    let bpe = if codex {
        o200k_base_singleton()
    } else {
        cl100k_base_singleton()
    };
    let data = regex::Regex::new(r"(?i)data:image/[a-z0-9.+-]+;base64,[A-Za-z0-9+/=]+").unwrap();
    let pieces = regex::Regex::new(r"\p{L}+|\p{N}+|\s+|[^\p{L}\p{N}\s]+").unwrap();
    let count_text = |s: &str| {
        let stripped = data.replace_all(s, "");
        let n = stripped.encode_utf16().count();
        let ascii = stripped.bytes().filter(u8::is_ascii).count();
        if n > 8000
            || n - ascii > 1000
            || pieces
                .find_iter(&stripped)
                .any(|p| p.as_str().encode_utf16().count() > 32)
        {
            ascii.div_ceil(4) + n - ascii
        } else {
            bpe.encode_ordinary(&stripped).len()
        }
    };
    let cost = |v: &Value| match v {
        Value::String(s) => count_text(s),
        Value::Null => 0,
        _ => count_text(&v.to_string()),
    };
    let mut n = cost(&body["instructions"]);
    if body["input"].is_string() {
        n += cost(&body["input"])
    }
    for item in arr(&body["input"]) {
        if item.is_string() {
            n += cost(item);
            continue;
        }
        if !item.is_object() {
            continue;
        }
        n += 4;
        for k in ["role", "content"] {
            if item[k].is_string() {
                n += cost(&item[k])
            }
        }
        for k in ["name", "arguments", "output", "call_id", "text", "summary"] {
            n += cost(&item[k])
        }
        for part in arr(&item["content"]) {
            n += match string(&part["type"]) {
                "input_text" | "output_text" | "summary_text" | "text" => cost(&part["text"]),
                "refusal" => cost(&part["refusal"]),
                "input_image" | "input_file" | "computer_screenshot" => 0,
                _ if part.is_object() || part.is_string() => cost(part),
                _ => 0,
            }
        }
    }
    let tools = arr(&body["tools"]);
    for t in tools {
        n += 4 + cost(t)
    }
    for k in ["tool_choice", "text", "reasoning"] {
        if let Some(v) = body.get(k)
            && !(k == "tool_choice" && v.is_string())
        {
            n += if v.is_null() { 1 } else { cost(v) }
        }
    }
    if n == 0 {
        0
    } else if tools.is_empty() {
        n + 10
    } else {
        (n as f64 * 1.05).ceil() as usize
    }
}
pub(super) async fn count(policy: Policy, body: axum::body::Bytes) -> Response {
    let bad = |s: &str| {
        (
            StatusCode::BAD_REQUEST,
            CORS,
            Json(json!({"error":{"message":s,"type":"invalid_request_error"}})),
        )
            .into_response()
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return bad("Invalid JSON");
    };
    if !v.is_object() {
        return bad("Request body must be a JSON object");
    }
    if ["model", "instructions"]
        .iter()
        .any(|k| v.get(k).is_some_and(|s| !s.is_string()))
        || v.get("tools").is_some_and(|t| !t.is_array())
        || v.get("input")
            .is_some_and(|i| !(i.is_array() || i.is_string()))
    {
        return bad("Invalid request");
    }
    if let Some(model) = v["model"].as_str()
        && policy.is_some_and(|p| !p.allows(model))
    {
        return fail(403, "Model not allowed");
    }
    match tokio::task::spawn_blocking(move || estimate(v)).await {
        Ok(n) => (
            CORS,
            Json(json!({"object":"response.input_tokens","input_tokens":n})),
        )
            .into_response(),
        Err(e) => internal(e.into()),
    }
}
