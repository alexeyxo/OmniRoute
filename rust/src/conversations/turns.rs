// Canonical content and identifiers shared by ingestion and the transcript view.
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

pub(super) fn hash(text: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(b"omniroute-conversation-fingerprint-v1").unwrap();
    mac.update(text.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub(super) struct Turn {
    pub role: &'static str,
    pub text: String,
    pub kind: &'static str,
    pub name: Option<String>,
}
impl Turn {
    pub fn digest(&self) -> String {
        hash(&format!("{} {}", self.role, self.text))
    }
}

fn content(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| {
                if let Some(s) = block.as_str() {
                    return Some(s.into());
                }
                match block["type"].as_str() {
                    Some("tool_use" | "function_call") => Some(format!(
                        "[tool_use {}]",
                        block["name"].as_str().unwrap_or("")
                    )),
                    Some("tool_result" | "function_call_output") => {
                        Some(content(if block["content"].is_null() {
                            &block["output"]
                        } else {
                            &block["content"]
                        }))
                    }
                    _ => block["text"].as_str().map(str::to_owned),
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => value.to_string(),
    }
}

fn parse(message: &Value) -> Option<Turn> {
    let ty = message["type"].as_str();
    let raw = message["role"].as_str().filter(|s| !s.is_empty());
    let role = match raw {
        Some("system" | "developer") => return None,
        Some("assistant" | "model") => "assistant",
        Some("function" | "tool") => "tool",
        Some(_) => "user",
        None if matches!(ty, Some("function_call" | "function_call_output")) => "tool",
        _ => return None,
    };
    let v = ["content", "text", "arguments", "output"]
        .iter()
        .map(|k| &message[*k])
        .find(|v| !v.is_null())?;
    let text = content(v);
    if text.is_empty() {
        return None;
    }
    let name = || message["name"].as_str().map(str::to_owned);
    let (kind, name) = match ty {
        Some("function_call") => ("tool_use", name()),
        Some("function_call_output") => ("tool_result", None),
        _ if role == "tool" => ("tool_result", name()),
        _ => ("text", None),
    };
    Some(Turn {
        role,
        text,
        kind,
        name,
    })
}

pub(super) fn extract(body: &Value) -> Vec<Turn> {
    if let Some(items) = body["messages"]
        .as_array()
        .or_else(|| body["input"].as_array())
    {
        return items.iter().filter_map(parse).collect();
    }
    if let Some(s) = body["input"].as_str().filter(|s| !s.is_empty()) {
        return vec![Turn {
            role: "user",
            text: s.into(),
            kind: "text",
            name: None,
        }];
    }
    parse(&body["input"]).into_iter().collect()
}

pub(super) fn tool_names(body: &Value) -> String {
    let mut names: Vec<_> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            tool["name"]
                .as_str()
                .or_else(|| tool["function"]["name"].as_str())
                .filter(|s| !s.is_empty())
        })
        .collect();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    names.join(",")
}
