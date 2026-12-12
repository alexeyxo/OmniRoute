// Responses input for a custom provider configured for Chat Completions.
use super::*;
use std::collections::HashSet;

fn part(v: &mut Value) {
    match v["type"].as_str() {
        Some("input_text" | "output_text") => *v = json!({"type":"text","text":v["text"]}),
        Some("input_image") => {
            let mut image = json!({"url":v["image_url"]});
            if let Some(detail) = v.get("detail") {
                image["detail"] = detail.clone();
            }
            *v = json!({"type":"image_url","image_url":image});
        }
        Some("input_file") => {
            let mut file = json!({});
            for key in ["file_data", "file_id", "file_url", "filename"] {
                if let Some(value) = v.get(key) {
                    file[key] = value.clone();
                }
            }
            *v = json!({"type":"file","file":file});
        }
        _ => {}
    }
}
fn encoded(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}
pub fn chat(mut body: Value) -> Result<Value> {
    ensure!(
        body["background"] != true,
        "Background mode requires a Responses provider"
    );
    let mut messages = vec![];
    if let Some(text) = body["instructions"].as_str().filter(|s| !s.is_empty()) {
        messages.push(json!({"role":"system","content":text}));
    }
    let input = body["input"].take();
    let items = match input {
        Value::String(s) => vec![json!({"role":"user","content":s})],
        Value::Array(items) => items,
        _ => bail!("Expected text or an array of input items"),
    };
    let mut ids = HashSet::new();
    let mut calls = vec![];
    let flush = |calls: &mut Vec<Value>, messages: &mut Vec<Value>| {
        if !calls.is_empty() {
            messages.push(
                json!({"role":"assistant","content":null,"tool_calls":std::mem::take(calls)}),
            );
        }
    };
    for mut item in items {
        match item["type"].as_str().unwrap_or("message") {
            "message" => {
                flush(&mut calls, &mut messages);
                let role = item["role"]
                    .as_str()
                    .context("Missing message role")?
                    .to_owned();
                let mut content = item["content"].take();
                if let Some(parts) = content.as_array_mut() {
                    parts.iter_mut().for_each(part);
                }
                messages.push(json!({"role":role,"content":content}));
            }
            "function_call" => {
                let name = item["name"].as_str().unwrap_or_default().trim();
                if name.is_empty() {
                    continue;
                }
                let id = item["call_id"].as_str().context("Missing call id")?;
                ids.insert(id.to_owned());
                let args = if item["arguments"].is_null() {
                    "{}".into()
                } else {
                    encoded(&item["arguments"])
                };
                calls.push(
                    json!({"id":id,"type":"function","function":{"name":name,"arguments":args}}),
                );
            }
            "function_call_output" => {
                flush(&mut calls, &mut messages);
                if let Some(id) = item["call_id"].as_str().filter(|id| ids.contains(*id)) {
                    messages.push(
                        json!({"role":"tool","tool_call_id":id,"content":encoded(&item["output"])}),
                    );
                }
            }
            "reasoning" => {}
            _ => bail!("Unsupported Responses input item"),
        }
    }
    flush(&mut calls, &mut messages);
    ensure!(!messages.is_empty(), "Missing input messages");
    body["messages"] = Value::Array(messages);
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            if tool["function"].is_object() {
                continue;
            }
            ensure!(
                tool["type"].is_null() || tool["type"] == "function",
                "Only function tools can be sent to chat models"
            );
            let mut function = json!({"name":tool["name"],"description":tool["description"].as_str().unwrap_or_default()});
            for key in ["parameters", "strict"] {
                if let Some(v) = tool.get(key) {
                    function[key] = v.clone();
                }
            }
            *tool = json!({"type":"function","function":function});
        }
    }
    match body["tool_choice"]["type"].as_str() {
        Some("function") if body["tool_choice"]["name"].is_string() => {
            body["tool_choice"] =
                json!({"type":"function","function":{"name":body["tool_choice"]["name"]}})
        }
        Some("allowed_tools" | "function") | None => {}
        _ => bail!("Unsupported tool choice for chat model"),
    }
    let fields = body.as_object_mut().context("Expected request object")?;
    for key in [
        "input",
        "instructions",
        "include",
        "store",
        "reasoning",
        "background",
    ] {
        fields.remove(key);
    }
    Ok(body)
}

#[test]
fn conversation_and_media() -> Result<()> {
    let v = chat(
        json!({"instructions":"system","prompt_cache_key":"keep","input":[
        {"role":"user","content":[{"type":"input_image","image_url":"data:fixture","detail":"low"},{"type":"input_file","file_id":"f"}]},
        {"type":"reasoning"},{"type":"function_call","name":"get","call_id":"a","arguments":{"x":1}},
        {"type":"function_call","name":"next","call_id":"b"},{"type":"function_call_output","call_id":"missing","output":"drop"},
        {"type":"function_call_output","call_id":"a","output":"result"}
    ],"tools":[{"type":"function","name":"get","strict":true}],"tool_choice":{"type":"function","name":"get"}}),
    )?;
    let m = &v["messages"];
    assert_eq!(m.as_array().unwrap().len(), 4);
    assert_eq!(m[1]["content"][0]["image_url"]["detail"], "low");
    assert_eq!(m[1]["content"][1]["file"]["file_id"], "f");
    assert_eq!(m[2]["tool_calls"][0]["function"]["arguments"], r#"{"x":1}"#);
    assert_eq!(m[2]["tool_calls"][1]["id"], "b");
    assert_eq!(m[3]["tool_call_id"], "a");
    assert_eq!(v["tools"][0]["function"]["strict"], true);
    assert_eq!(v["tool_choice"]["function"]["name"], "get");
    assert_eq!(v["prompt_cache_key"], "keep");
    assert!(v.get("input").is_none());
    assert_eq!(
        chat(json!({"input":"hello"}))?["messages"][0]["content"],
        "hello"
    );
    assert!(chat(json!({"input":"a","tools":[{"type":"web_search"}]})).is_err());
    Ok(())
}
