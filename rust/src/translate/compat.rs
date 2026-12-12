use super::*;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

// Stable within replayed requests and cache lookups. Keep explicit links even
// when tools finish out of order. Fall back to call order for missing links.
pub fn normalize(body: &mut Value, options: &Value, protocol: &str) {
    let flag = |key: &str| {
        options["compatByProtocol"][protocol][key]
            .as_bool()
            .or_else(|| options[key].as_bool())
    };
    let compact = flag("normalizeToolCallId") == Some(true);
    let map_developer = flag("preserveOpenAIDeveloperRole") == Some(false);
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let mut used = HashSet::new();
    let mut by_name = HashMap::<String, usize>::new();
    let mut pending = Vec::<Option<String>>::new();
    let mut next = 0;
    for (index, message) in messages.iter_mut().enumerate() {
        let Some(role) = message["role"].as_str() else {
            continue;
        };
        if map_developer && role.eq_ignore_ascii_case("developer") {
            message["role"] = json!("system");
        } else if role == "tool" {
            let target = message["tool_call_id"]
                .as_str()
                .and_then(|id| by_name.get(id))
                .copied()
                .unwrap_or(next);
            if let Some(id) = pending.get_mut(target).and_then(Option::take) {
                message["tool_call_id"] = json!(id);
                while pending.get(next).is_some_and(Option::is_none) {
                    next += 1;
                }
            }
        } else if role == "assistant" || role.eq_ignore_ascii_case("model") {
            message["role"] = json!("assistant");
            pending.clear();
            by_name.clear();
            next = 0;
            let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) else {
                continue;
            };
            for (i, call) in calls.iter_mut().enumerate() {
                if !call.is_object() {
                    continue;
                }
                if call["type"].as_str().is_none_or(str::is_empty) {
                    call["type"] = json!("function");
                }
                if let Some(args) = call
                    .get_mut("function")
                    .and_then(|f| f.get_mut("arguments"))
                    && !args.is_null()
                    && !args.is_string()
                {
                    *args = json!(args.to_string());
                }
                let original = call["id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("call_{index}_{i}"));
                let id = if compact {
                    let mut nonce = 0;
                    loop {
                        let hash =
                            Sha256::digest(format!("{index}:{i}:{original}:{nonce}").as_bytes());
                        let candidate = hex::encode(&hash[..5])[..9].to_owned();
                        if used.insert(candidate.clone()) {
                            break candidate;
                        }
                        nonce += 1;
                    }
                } else {
                    original.clone()
                };
                by_name.insert(original, pending.len());
                call["id"] = json!(id);
                pending.push(Some(id));
            }
        }
    }
}
#[test]
fn protocol_flags_and_reordered_tools() {
    let options = json!({"normalizeToolCallId":false,"preserveOpenAIDeveloperRole":true,"compatByProtocol":{"openai":{"normalizeToolCallId":true,"preserveOpenAIDeveloperRole":false}}});
    let mut request = json!({"messages":[{"role":"developer"},{"role":"model","tool_calls":[{"id":"one","function":{"arguments":{"a":1}}},{"id":"two"}]},{"role":"tool","tool_call_id":"two"},{"role":"tool"},{"role":"assistant"},{"role":"tool","tool_call_id":"one"}]});
    let mut original = request.clone();
    normalize(&mut request, &options, "openai");
    let m = &request["messages"];
    assert_eq!(m[0]["role"], "system");
    assert_eq!(m[1]["role"], "assistant");
    let calls = &m[1]["tool_calls"];
    assert_eq!(calls[0]["function"]["arguments"], r#"{"a":1}"#);
    assert_eq!(calls[0]["id"].as_str().unwrap().len(), 9);
    assert_ne!(calls[0]["id"], calls[1]["id"]);
    assert_eq!(m[2]["tool_call_id"], calls[1]["id"]);
    assert_eq!(m[3]["tool_call_id"], calls[0]["id"]);
    assert_eq!(m[5]["tool_call_id"], "one");
    normalize(&mut original, &options, "claude");
    assert_eq!(original["messages"][0]["role"], "developer");
    assert_eq!(original["messages"][2]["tool_call_id"], "two");
}
