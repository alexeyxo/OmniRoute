// Estimate the final serialized request in the same units as contextManager.ts.
// Never copy an inline attachment into the log or price its base64 as text.
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;

fn text_chars(text: &str, quoted: bool) -> usize {
    let mut size = if quoted { 2 } else { 0 };
    for c in text.chars() {
        size += match c as u32 {
            0x3000..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0x20000..=0x2fa1f => {
                c.len_utf16() + 3
            }
            8..=10 | 12 | 13 | 34 | 92 if quoted => 2,
            0..=31 if quoted => 6,
            _ => c.len_utf16(),
        };
    }
    size
}

fn first<'a>(values: &[&'a Value]) -> &'a Value {
    values
        .iter()
        .copied()
        .find(|v| !v.is_null())
        .unwrap_or(&Value::Null)
}

fn media(v: &Value) -> Option<usize> {
    static IMAGE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("^data:image/[a-zA-Z0-9.+-]+;base64,").unwrap());
    static FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new("^data:[^;,]+;base64,").unwrap());
    static AV: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new("(?i)^data:(?:audio|video)/[a-z0-9.+-]{1,64};base64,").unwrap()
    });
    fn url(v: &Value) -> &str {
        v.as_str().or_else(|| v["url"].as_str()).unwrap_or("")
    }
    let kind = v["type"].as_str().unwrap_or("");
    let base64 = v["source"]["type"] == "base64" && v["source"]["data"].is_string();
    if IMAGE.is_match(url(&v["image_url"]))
        || (kind == "image" && (base64 || IMAGE.is_match(v["image"].as_str().unwrap_or(""))))
        || first(&[&v["inlineData"], &v["inline_data"]])["data"].is_string()
    {
        return Some(1200 * 4 + r#"{"__image_token_estimate__":1200}"#.len());
    }
    let file = |x: &Value| x.as_str().is_some_and(|s| FILE.is_match(s));
    if (kind == "input_file" && file(&v["file_data"]))
        || (kind == "file" && (file(&v["file"]["data"]) || file(&v["file"]["file_data"])))
        || (kind == "document" && base64)
        || (kind == "input_audio" && v["input_audio"]["data"].is_string())
        || AV.is_match(url(first(&[
            &v["video_url"],
            &v["input_video"],
            &v["audio_url"],
        ])))
    {
        return Some(1200 * 4 + r#"{"__document_token_estimate__":1200}"#.len());
    }
    None
}

fn chars(v: &Value) -> usize {
    match v {
        Value::String(s) => text_chars(s, true),
        Value::Object(m) => media(v).unwrap_or_else(|| {
            2 + m.len().saturating_sub(1)
                + m.iter()
                    .map(|(k, v)| text_chars(k, true) + 1 + chars(v))
                    .sum::<usize>()
        }),
        Value::Array(a) => 2 + a.len().saturating_sub(1) + a.iter().map(chars).sum::<usize>(),
        Value::Number(n) => n.to_string().trim_end_matches(".0").len(),
        Value::Bool(false) => 5,
        Value::Bool(true) | Value::Null => 4,
    }
}
fn estimate(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(false) => 0,
        Value::Number(n) if n.as_f64() == Some(0.) => 0,
        Value::String(s) => text_chars(s, false).div_ceil(4),
        _ => chars(v).div_ceil(4),
    }
}
fn deferred(tool: &Value) -> bool {
    tool["defer_loading"] == true || tool["function"]["defer_loading"] == true
}
fn bucket(tool: &Value) -> usize {
    let name = first(&[&tool["name"], &tool["function"]["name"]])
        .as_str()
        .unwrap_or("");
    if deferred(tool) {
        2
    } else if tool["type"] == "mcp"
        || name
            .strip_prefix("proxy_")
            .unwrap_or(name)
            .starts_with("mcp__")
    {
        1
    } else {
        0
    }
}
fn measure_tool(counts: &mut [usize; 3], tool: &Value) {
    if let Some(list) = first(&[
        &tool["functionDeclarations"],
        &tool["function_declarations"],
    ])
    .as_array()
    {
        for item in list {
            counts[bucket(item)] += estimate(item);
        }
        return;
    }
    if tool["type"] == "namespace"
        && !deferred(tool)
        && let Some(children) = tool["tools"].as_array()
    {
        let n = children.iter().filter(|c| deferred(c)).count();
        if n > 0 && n == children.len() {
            counts[2] += estimate(tool);
            return;
        }
        if n > 0 {
            // Measure the two arrays independently without cloning tool schemas.
            let array_size = |want: bool, len: usize| {
                2 + len - 1
                    + children
                        .iter()
                        .filter(|c| deferred(c) == want)
                        .map(chars)
                        .sum::<usize>()
            };
            counts[2] += array_size(true, n).div_ceil(4);
            counts[bucket(tool)] += (chars(tool) - chars(&tool["tools"])
                + array_size(false, children.len() - n))
            .div_ceil(4);
            return;
        }
    }
    counts[bucket(tool)] += estimate(tool);
}

pub(crate) fn measure(body: &Value) -> Option<String> {
    let nested = &body["request"];
    let input = first(&[
        &body["messages"],
        &body["input"],
        &body["contents"],
        &nested["contents"],
    ]);
    let tools = first(&[&body["tools"], &nested["tools"]]);
    let system = first(&[
        &body["system"],
        &body["systemInstruction"],
        &body["system_instruction"],
        &nested["systemInstruction"],
        &nested["system_instruction"],
    ]);
    if [input, tools, system, &body["instructions"]]
        .iter()
        .all(|v| v.is_null())
    {
        return None;
    }
    let mut context = estimate(system) + estimate(&body["instructions"]);
    let mut messages = 0;
    for item in input
        .as_array()
        .map_or_else(|| std::slice::from_ref(input), Vec::as_slice)
    {
        if matches!(item["role"].as_str(), Some("system" | "developer")) {
            context += estimate(item);
        } else {
            messages += estimate(item);
        }
    }
    let mut counts = [0; 3];
    if let Some(list) = tools.as_array() {
        for tool in list {
            measure_tool(&mut counts, tool);
        }
    }
    let [tools, mcp, deferred] = counts;
    Some(json!({"messages":messages,"context":context,"tools":tools,"mcp":mcp,"memory":0,"skills":0,"deferred":deferred}).to_string())
}
