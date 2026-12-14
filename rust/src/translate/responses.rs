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

// Convert the reply only for a Responses request routed to a Chat provider.
// Native Responses endpoints and compact subresources keep their own wire format.
struct Reply {
    response: Value,
    message: Value,
    text: String,
    calls: ToolCalls,
    sequence: usize,
    stream: bool,
    finished: bool,
    incomplete: bool,
}

impl Reply {
    fn new(first: &Value, model: &str, stream: bool) -> Self {
        let id = format!(
            "resp_{}",
            first["id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        );
        let created = first["created"].as_u64().unwrap_or_else(timestamp);
        Self {
            response: json!({"id":id,"object":"response","created_at":created,"model":model,"status":"in_progress","background":false,"error":null,"output":[],"usage":null}),
            message: json!({"id":format!("msg_{id}_0"),"type":"message","role":"assistant","content":[]}),
            text: String::new(),
            calls: ToolCalls::default(),
            sequence: 0,
            stream,
            finished: false,
            incomplete: false,
        }
    }
    fn event(&mut self, out: &mut String, name: &str, mut value: Value) {
        if !self.stream {
            return;
        }
        value["type"] = name.into();
        value["sequence_number"] = self.sequence.into();
        self.sequence += 1;
        out.push_str(&format!("event: {name}\ndata: {value}\n\n"));
    }
    fn add(&mut self, part: &Value, out: &mut String) -> Result<()> {
        ensure!(
            part.get("error").is_none_or(Value::is_null),
            "Upstream error"
        );
        if self.stream && self.sequence == 0 {
            for name in ["response.created", "response.in_progress"] {
                self.event(out, name, json!({"response":self.response}));
            }
        }
        if let Some(usage) = part.get("usage").filter(|u| u.is_object()) {
            let input = usage["prompt_tokens"].as_u64().unwrap_or(0);
            let output = usage["completion_tokens"].as_u64().unwrap_or(0);
            let evidence = |field: &Value| {
                if field.is_number() {
                    "reported"
                } else {
                    "unknown"
                }
            };
            self.response["usage"] = json!({"input_tokens":input,"output_tokens":output,"total_tokens":usage["total_tokens"].as_u64().unwrap_or(input.saturating_add(output)),
                "usage_evidence":{"input":{"source":evidence(&usage["prompt_tokens"])},"output":{"source":evidence(&usage["completion_tokens"])},"cacheRead":{"source":evidence(&usage["prompt_tokens_details"]["cached_tokens"])},"cacheCreation":{"source":"unknown"}}});
            if let Some(n) = usage["prompt_tokens_details"]["cached_tokens"].as_u64() {
                self.response["usage"]["input_tokens_details"] = json!({"cached_tokens":n});
            }
        }
        let choice = &part["choices"][0];
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finished = true;
            self.incomplete = reason == "length";
        }
        let delta = choice.get("delta").unwrap_or(&choice["message"]);
        if let Some(text) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            ensure!(
                self.text.len() + text.len() <= 32 * 1024 * 1024,
                "Response too large"
            );
            if self.text.is_empty() {
                self.event(
                    out,
                    "response.output_item.added",
                    json!({"output_index":0,"item":self.message}),
                );
                self.event(out,"response.content_part.added",json!({"item_id":self.message["id"],"output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}));
            }
            self.text.push_str(text);
            self.event(out,"response.output_text.delta",json!({"item_id":self.message["id"],"output_index":0,"content_index":0,"delta":text}));
        }
        self.calls.add(&delta["tool_calls"])
    }
    fn end(&mut self, out: &mut String) -> Result<()> {
        let mut items = vec![];
        if !self.text.is_empty() {
            let part = json!({"type":"output_text","text":self.text,"annotations":[]});
            self.event(out,"response.output_text.done",json!({"item_id":self.message["id"],"output_index":0,"content_index":0,"text":self.text}));
            self.event(out,"response.content_part.done",json!({"item_id":self.message["id"],"output_index":0,"content_index":0,"part":part}));
            self.message["content"] = json!([part]);
            self.event(
                out,
                "response.output_item.done",
                json!({"output_index":0,"item":self.message}),
            );
            items.push(self.message.clone());
        }
        for call in self.calls.complete()? {
            let index = items.len();
            let id = format!("fc_{}_{}", self.response["id"].as_str().unwrap(), index);
            let mut item = json!({"id":id,"type":"function_call","name":call["name"],"call_id":call["id"],"arguments":"","status":"in_progress"});
            let args = call["args"].to_string();
            self.event(
                out,
                "response.output_item.added",
                json!({"output_index":index,"item":item}),
            );
            self.event(
                out,
                "response.function_call_arguments.delta",
                json!({"output_index":index,"item_id":id,"delta":args}),
            );
            self.event(
                out,
                "response.function_call_arguments.done",
                json!({"output_index":index,"item_id":id,"arguments":args}),
            );
            item["arguments"] = args.into();
            item["status"] = "completed".into();
            self.event(
                out,
                "response.output_item.done",
                json!({"output_index":index,"item":item}),
            );
            items.push(item);
        }
        ensure!(
            !items.is_empty() || self.finished,
            "No response from upstream"
        );
        self.response["output"] = items.into();
        self.response["output_text"] = self.text.clone().into();
        let status = if self.incomplete {
            "incomplete"
        } else {
            "completed"
        };
        self.response["status"] = status.into();
        if self.incomplete {
            self.response["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        self.event(
            out,
            &format!("response.{status}"),
            json!({"response":self.response}),
        );
        Ok(())
    }
}
pub async fn reply(r: reqwest::Response, model: &str, stream: bool) -> Response {
    let sse = r
        .headers()
        .get("content-type")
        .is_some_and(|s| s.as_bytes().starts_with(b"text/event-stream"));
    if !sse {
        let Ok(body) = r.json::<Value>().await else {
            return error(StatusCode::BAD_GATEWAY, "Invalid Chat response");
        };
        let mut state = Reply::new(&body, model, stream);
        let mut out = String::new();
        if state
            .add(&body, &mut out)
            .and_then(|_| state.end(&mut out))
            .is_err()
        {
            return error(StatusCode::BAD_GATEWAY, "Invalid Chat response");
        }
        if !stream {
            return Json(state.response).into_response();
        }
        return (
            [
                ("content-type", "text/event-stream"),
                ("cache-control", "no-cache"),
            ],
            out,
        )
            .into_response();
    }
    let model = model.to_owned();
    let mut chunks = r.bytes_stream();
    let converted = async_stream::try_stream! {
        let mut buffer=Vec::new();
        let mut state:Option<Reply>=None;
        'upstream: while let Some(chunk)=chunks.next().await{
            for byte in chunk.map_err(std::io::Error::other)?{
                if byte!=b'\n' {
                    if buffer.len()>=4*1024*1024 {Err(std::io::Error::other("SSE line too long"))?}
                    buffer.push(byte);
                    continue;
                }
                let line=std::mem::take(&mut buffer);
                let Some(value)=line.strip_prefix(b"data:") else{continue};
                if value.trim_ascii()==b"[DONE]" {break 'upstream;}
                let chunk:Value=serde_json::from_slice(value).map_err(std::io::Error::other)?;
                let current=state.get_or_insert_with(||Reply::new(&chunk,&model,stream));
                let mut out=String::new();
                current.add(&chunk,&mut out).map_err(std::io::Error::other)?;
                if !out.is_empty(){yield Bytes::from(out);}
            }
        }
        let mut state=state.filter(|s|s.finished).ok_or_else(||std::io::Error::other("Incomplete Chat stream"))?;
        let mut out=String::new();
        state.end(&mut out).map_err(std::io::Error::other)?;
        if stream {yield Bytes::from(out);}else{yield Bytes::from(state.response.to_string());}
    };
    fn typed(s: impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static) -> Body {
        Body::from_stream(s)
    }
    if !stream {
        return match axum::body::to_bytes(typed(converted), 64 * 1024 * 1024).await {
            Ok(bytes) => ([("content-type", "application/json")], bytes).into_response(),
            Err(_) => error(StatusCode::BAD_GATEWAY, "Incomplete Chat stream"),
        };
    }
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(typed(converted))
        .unwrap()
}

#[test]
fn split_tool_call_and_usage() -> Result<()> {
    let mut state = Reply::new(&json!({"id":"sample"}), "model", true);
    let mut out = String::new();
    for delta in [
        json!({"index":0,"id":"call_a","function":{"name":"lookup","arguments":"{\"x\":"}}),
        json!({"index":0,"function":{"arguments":"1}"}}),
    ] {
        state.add(
            &json!({"choices":[{"delta":{"tool_calls":[delta]}}]}),
            &mut out,
        )?;
    }
    state.add(
        &json!({"choices":[{"finish_reason":"tool_calls"}]}),
        &mut out,
    )?;
    state.add(
        &json!({"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}),
        &mut out,
    )?;
    state.end(&mut out)?;
    assert_eq!(state.response["output"][0]["arguments"], r#"{"x":1}"#);
    assert_eq!(state.response["output"][0]["call_id"], "call_a");
    assert_eq!(state.response["usage"]["total_tokens"], 6);
    assert!(out.contains("event: response.function_call_arguments.done"));
    assert!(out.contains("event: response.completed"));
    Ok(())
}
