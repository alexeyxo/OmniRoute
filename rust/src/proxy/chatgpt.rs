//! Sign in with ChatGPT has a separate Responses contract from the Codex API.
use super::*;
fn supported(tools: &Value, depth: u8) -> bool {
    depth <= 5
        && tools.as_array().is_some_and(|items| {
            items.iter().all(|t| match t["type"].as_str() {
                Some("function" | "custom" | "web_search" | "web_search_preview") => true,
                Some("namespace") => supported(&t["tools"], depth + 1),
                _ => false,
            })
        })
}
pub(super) fn prepare(v: &mut Value, model: &str) -> bool {
    let Some(o) = v.as_object_mut() else {
        return false;
    };
    o.retain(|k, _| {
        !k.starts_with('_')
            && !matches!(
                k.as_str(),
                "background"
                    | "conversation"
                    | "max_output_tokens"
                    | "max_tokens"
                    | "max_completion_tokens"
                    | "max_tool_calls"
                    | "metadata"
                    | "moderation"
                    | "multi_agent"
                    | "prompt"
                    | "prompt_cache_retention"
                    | "safety_identifier"
                    | "temperature"
                    | "top_logprobs"
                    | "top_p"
                    | "truncation"
                    | "user"
                    | "previous_response_id"
            )
    });
    let mut input = match v["input"].take() {
        Value::String(s) => vec![json!({"role":"user","content":s})],
        Value::Array(a) => a,
        _ => vec![],
    };
    for item in &mut input {
        if !item.is_object() || item["type"] == "additional_tools" && !supported(&item["tools"], 0)
        {
            return false;
        }
        if item["role"] == "system" {
            item["role"] = json!("developer");
        }
    }
    if let Some(tools) = v.get_mut("tools") {
        if !supported(tools, 0) {
            return false;
        }
        let (client, server): (Vec<_>, Vec<_>) = tools
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .partition(|t| matches!(t["type"].as_str(), Some("function" | "custom")));
        if !client.is_empty() {
            input.insert(
                0,
                json!({"type":"additional_tools","role":"developer","tools":client}),
            )
        }
        *tools = Value::Array(server);
    }
    v["input"] = Value::Array(input);
    v["model"] = json!(model);
    v["store"] = json!(false);
    v["stream"] = json!(true);
    true
}

pub(super) async fn collect(r: reqwest::Response) -> Response {
    let failure = || error(StatusCode::BAD_GATEWAY, "No completed ChatGPT response");
    let mut r = r;
    let mut data = Vec::new();
    loop {
        match r.chunk().await {
            Ok(Some(chunk)) if data.len() + chunk.len() <= 16 * 1024 * 1024 => data.extend(chunk),
            Ok(None) => break,
            _ => return failure(),
        }
    }
    for line in data.split(|b| *b == b'\n') {
        if let Some(raw) = line.strip_prefix(b"data:")
            && let Ok(v) = serde_json::from_slice::<Value>(raw)
            && matches!(
                v["type"].as_str(),
                Some("response.completed" | "response.incomplete")
            )
            && v["response"].is_object()
        {
            return Json(v["response"].clone()).into_response();
        }
    }
    failure()
}
