pub(crate) mod compat;
pub(crate) mod responses;
use super::*;
use crate::{config::Format, routing::timestamp};
use anyhow::{Context, bail};
use axum::body::{Body, Bytes};
use futures_util::StreamExt;

fn text(v: &Value) -> Result<String> {
    if let Some(s) = v.as_str() {
        return Ok(s.into());
    }
    let mut out = String::new();
    for part in v.as_array().context("Expected text content")? {
        ensure!(part["type"] == "text", "Only text blocks can be translated");
        out.push_str(part["text"].as_str().context("Invalid text block")?);
    }
    Ok(out)
}
fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("Expected {k}"))
}
fn image(part: &Value, to: Format) -> Result<Value> {
    if to == Format::Anthropic {
        let url = field(&part["image_url"], "url")?;
        if let Some((mime, data)) = url
            .strip_prefix("data:")
            .and_then(|s| s.split_once(";base64,"))
        {
            ensure!(
                matches!(
                    mime,
                    "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                ) && !data.is_empty(),
                "Invalid image data"
            );
            return Ok(
                json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}),
            );
        }
        ensure!(
            url.starts_with("https://") || url.starts_with("http://"),
            "Unsupported image URL"
        );
        Ok(json!({"type":"image","source":{"type":"url","url":url}}))
    } else {
        let source = &part["source"];
        let url = match source["type"].as_str() {
            Some("url") => field(source, "url")?.to_string(),
            Some("base64") => format!(
                "data:{};base64,{}",
                field(source, "media_type")?,
                field(source, "data")?
            ),
            _ => bail!("Unsupported image source"),
        };
        Ok(json!({"type":"image_url","image_url":{"url":url}}))
    }
}
fn call_to_block(call: &Value) -> Result<Value> {
    let f = &call["function"];
    let raw = f["arguments"].as_str().unwrap_or("{}");
    let args: Value = serde_json::from_str(if raw.is_empty() { "{}" } else { raw })?;
    ensure!(args.is_object(), "Tool input must be an object");
    Ok(json!({"type":"tool_use","id":field(call,"id")?,"name":field(f,"name")?,"input":args}))
}
fn assistant(msg: &Value, to: Format) -> Result<Value> {
    if to == Format::Anthropic {
        let mut blocks = vec![];
        if !msg["content"].is_null() {
            let content = text(&msg["content"])?;
            if !content.is_empty() {
                blocks.push(json!({"type":"text","text":content}));
            }
        }
        for call in msg["tool_calls"].as_array().into_iter().flatten() {
            blocks.push(call_to_block(call)?);
        }
        ensure!(!blocks.is_empty(), "Empty assistant message");
        return Ok(json!({"role":"assistant","content":blocks}));
    }
    let mut calls = vec![];
    let mut content = msg["content"].as_str().unwrap_or_default().to_string();
    for part in msg["content"].as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("text") => content.push_str(part["text"].as_str().context("Invalid text")?),
            Some("tool_use") => {
                ensure!(part["input"].is_object(), "Tool input must be an object");
                calls.push(json!({"id":field(part,"id")?,"type":"function","function":{"name":field(part,"name")?,"arguments":part["input"].to_string()}}));
            }
            Some("thinking" | "redacted_thinking") => (),
            _ => bail!("Unsupported assistant content"),
        }
    }
    ensure!(
        msg["content"].is_string() || msg["content"].is_array(),
        "Invalid assistant content"
    );
    let mut out = json!({"role":"assistant","content":content});
    if !calls.is_empty() {
        if content.is_empty() {
            out["content"] = Value::Null
        }
        out["tool_calls"] = calls.into();
    }
    Ok(out)
}
fn tools(input: &Value, out: &mut Value, to: Format) -> Result<()> {
    if let Some(list) = input.get("tools") {
        let mut defs = vec![];
        for item in list.as_array().context("Expected tools array")? {
            let f = if to == Format::Anthropic {
                &item["function"]
            } else {
                item
            };
            let name = field(f, "name")?;
            let schema = f
                .get("parameters")
                .or_else(|| f.get("input_schema"))
                .cloned()
                .unwrap_or_else(|| json!({"type":"object","properties":{}}));
            ensure!(schema.is_object(), "Invalid tool schema");
            let description = f["description"].as_str().unwrap_or_default();
            defs.push(if to==Format::Anthropic{json!({"name":name,"description":description,"input_schema":schema})}
            else{json!({"type":"function","function":{"name":name,"description":description,"parameters":schema}})});
        }
        if !defs.is_empty() {
            out["tools"] = defs.into();
        }
    }
    if let Some(choice) = input.get("tool_choice") {
        out["tool_choice"] = if to == Format::Anthropic {
            match choice.as_str() {
                Some("auto" | "none") => json!({"type":choice}),
                Some("required") => json!({"type":"any"}),
                None if choice["type"] == "function" => {
                    json!({"type":"tool","name":field(&choice["function"],"name")?})
                }
                _ => bail!("Invalid tool choice"),
            }
        } else {
            match choice["type"].as_str() {
                Some("auto" | "none") => choice["type"].clone(),
                Some("any") => json!("required"),
                Some("tool") => {
                    json!({"type":"function","function":{"name":field(choice,"name")?}})
                }
                _ => bail!("Invalid tool choice"),
            }
        };
        if to == Format::Openai
            && let Some(b) = choice["disable_parallel_tool_use"].as_bool()
        {
            out["parallel_tool_calls"] = json!(!b);
        }
    }
    if to == Format::Anthropic
        && out.get("tools").is_some()
        && let Some(b) = input["parallel_tool_calls"].as_bool()
    {
        if out.get("tool_choice").is_none() {
            out["tool_choice"] = json!({"type":"auto"})
        }
        out["tool_choice"]["disable_parallel_tool_use"] = json!(!b)
    }
    Ok(())
}
fn messages(input: &Value, to: Format, system: &mut Vec<String>) -> Result<Vec<Value>> {
    let mut out: Vec<Value> = Vec::new();
    for msg in input["messages"].as_array().context("Missing messages")? {
        match msg["role"].as_str() {
            Some("system" | "developer") => system.push(text(&msg["content"])?),
            Some("assistant") => out.push(assistant(msg, to)?),
            Some("tool") if to == Format::Anthropic => {
                let block = json!({"type":"tool_result","tool_use_id":field(msg,"tool_call_id")?,"content":text(&msg["content"])?});
                if let Some(prev) = out.last_mut()
                    && prev["role"] == "user"
                    && prev["content"][0]["type"] == "tool_result"
                {
                    prev["content"].as_array_mut().unwrap().push(block);
                } else {
                    out.push(json!({"role":"user","content":[block]}));
                }
            }
            Some("user") => {
                if let Some(s) = msg["content"].as_str() {
                    out.push(json!({"role":"user","content":s}));
                    continue;
                }
                let mut parts = vec![];
                for p in msg["content"].as_array().context("Expected user content")? {
                    match p["type"].as_str(){
                        Some("text")=>parts.push(json!({"type":"text","text":p["text"].as_str().context("Invalid text")?})),
                        Some("image") if to==Format::Openai=>parts.push(image(p,to)?),
                        Some("image_url") if to==Format::Anthropic=>parts.push(image(p,to)?),
                        Some("tool_result") if to==Format::Openai=>out.push(json!({"role":"tool","tool_call_id":field(p,"tool_use_id")?,"content":text(&p["content"])?})),
                        _=>bail!("Unsupported content block")
                    }
                }
                if !parts.is_empty() {
                    out.push(json!({"role":"user","content":parts}));
                }
            }
            _ => bail!("Unsupported message role"),
        }
    }
    Ok(out)
}

pub fn request(input: &Value, to: Format) -> Result<Value> {
    let mut out = json!({});
    if to == Format::Openai && input["stream"] == true {
        out["stream_options"] = json!({"include_usage":true});
    }
    for name in ["stream", "temperature", "top_p", "max_tokens"] {
        if let Some(v) = input.get(name) {
            out[name] = v.clone()
        }
    }
    for field in [
        "thinking",
        "response_format",
        "reasoning_effort",
        "functions",
    ] {
        ensure!(
            input.get(field).is_none(),
            "Unsupported cross-format option: {field}"
        );
    }
    tools(input, &mut out, to)?;
    let mut system = vec![];
    if let Some(s) = input.get("system") {
        system.push(text(s)?)
    }
    let mut messages = messages(input, to, &mut system)?;
    if to == Format::Anthropic {
        if !system.is_empty() {
            out["system"] = system.join("\n").into()
        }
        let requested = input["max_tokens"]
            .as_i64()
            .or_else(|| input["max_completion_tokens"].as_i64())
            .filter(|n| *n != 0)
            .unwrap_or(64000);
        let min = if input["tools"].as_array().is_some_and(|a| !a.is_empty()) {
            32000
        } else {
            1
        };
        out["max_tokens"] = json!(requested.max(min));
        if let Some(stop) = input.get("stop") {
            out["stop_sequences"] = if stop.is_string() {
                json!([stop])
            } else {
                stop.clone()
            }
        }
    } else {
        if !system.is_empty() {
            messages.insert(0, json!({"role":"system","content":system.join("\n")}))
        }
        if let Some(stop) = input.get("stop_sequences") {
            out["stop"] = stop.clone()
        }
    }
    out["messages"] = messages.into();
    Ok(out)
}
fn finish(reason: &Value) -> &'static str {
    match reason.as_str() {
        Some("length") => "max_tokens",
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        Some("tool_calls") => "tool_use",
        Some("stop") => "end_turn",
        _ => "stop",
    }
}
fn convert(data: Value, from: Format, model: &str) -> Result<Value> {
    let usage = &data["usage"];
    let id = &data["id"];
    if from == Format::Anthropic {
        let input = usage["input_tokens"].as_u64().unwrap_or_default();
        let output = usage["output_tokens"].as_u64().unwrap_or_default();
        Ok(
            json!({"id":id,"object":"chat.completion","model":model,"created":timestamp(),
          "choices":[{"index":0,"finish_reason":finish(&data["stop_reason"]),"message":assistant(&data,Format::Openai)?}],
          "usage":{"prompt_tokens":input,"completion_tokens":output,"total_tokens":input.saturating_add(output),"cache_read_input_tokens":usage["cache_read_input_tokens"],"cache_creation_input_tokens":usage["cache_creation_input_tokens"]}}),
        )
    } else {
        let choice = &data["choices"][0];
        Ok(
            json!({"id":id,"type":"message","role":"assistant","model":model,"stop_reason":finish(&choice["finish_reason"]),"stop_sequence":null,
            "content":assistant(&choice["message"],Format::Anthropic)?["content"],"usage":{"input_tokens":usage["prompt_tokens"],"output_tokens":usage["completion_tokens"],"cache_read_input_tokens":usage["prompt_tokens_details"]["cached_tokens"]}}),
        )
    }
}
#[derive(Default)]
struct ToolDelta {
    id: String,
    name: String,
    arguments: String,
}
#[derive(Default)]
pub struct ToolCalls {
    items: std::collections::BTreeMap<u64, ToolDelta>,
    bytes: usize,
}
impl ToolCalls {
    pub fn add(&mut self, calls: &Value) -> Result<()> {
        for (position, call) in calls.as_array().into_iter().flatten().enumerate() {
            let index = call["index"].as_u64().unwrap_or(position as u64);
            ensure!(index < 128, "Invalid tool index");
            let tc = self.items.entry(index).or_default();
            for (target, field) in [
                (&mut tc.id, &call["id"]),
                (&mut tc.name, &call["function"]["name"]),
                (&mut tc.arguments, &call["function"]["arguments"]),
            ] {
                let part = field.as_str().unwrap_or_default();
                self.bytes += part.len();
                ensure!(self.bytes <= 4 * 1024 * 1024, "Tool calls too large");
                target.push_str(part);
            }
        }

        Ok(())
    }
    pub fn complete(&self) -> Result<Vec<Value>> {
        self.items
            .values()
            .map(|call| {
                ensure!(!call.name.is_empty(), "Missing tool name");
                let args = if call.arguments.is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&call.arguments)?
                };
                ensure!(args.is_object(), "Invalid tool arguments");
                Ok(json!({"id":call.id,"name":call.name,"args":args}))
            })
            .collect()
    }
}
struct Events {
    tool_indices: std::collections::BTreeMap<u64, usize>,
    from: Format,
    model: String,
    id: String,
    started: bool,
    done: bool,
    text: bool,
    tools: ToolCalls,
    finish: Option<&'static str>,
    usage: Value,
}
impl Events {
    fn new(from: Format, model: &str) -> Self {
        Self {
            tool_indices: Default::default(),
            from,
            model: model.to_owned(),
            id: format!("msg_{}", uuid::Uuid::new_v4()),
            started: false,
            done: false,
            text: false,
            tools: Default::default(),
            finish: None,
            usage: json!({}),
        }
    }
    fn event(&mut self, line: &str) -> Result<String> {
        let Some(raw) = line
            .strip_prefix("data:")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(String::new());
        };
        let data = if raw == "[DONE]" {
            Value::Null
        } else {
            serde_json::from_str(raw)?
        };
        ensure!(data.get("error").is_none(), "Upstream streaming error");
        if self.from == Format::Anthropic {
            self.openai_delta(&data)
        } else {
            self.claude_delta(&data, raw == "[DONE]")
        }
    }
    fn openai_delta(&mut self, data: &Value) -> Result<String> {
        let index = data["index"].as_u64().unwrap_or_default();
        let block = &data["content_block"];
        let (delta, reason) = match data["type"].as_str() {
            Some("message_start") => {
                self.usage = data["message"]["usage"].clone();
                (json!({"role":"assistant"}), Value::Null)
            }
            Some("content_block_start") if block["type"] == "tool_use" => {
                let i = self.tool_indices.len();
                ensure!(i < 128, "Too many tool calls");
                self.tool_indices.insert(index, i);
                let args = if block["input"].is_object() && block["input"] != json!({}) {
                    block["input"].to_string()
                } else {
                    String::new()
                };
                (
                    json!({"tool_calls":[{"index":i,"type":"function","id":field(block,"id")?,"function":{"name":field(block,"name")?,"arguments":args}}]}),
                    Value::Null,
                )
            }
            Some("content_block_delta") if data["delta"]["type"] == "input_json_delta" => {
                let i = self
                    .tool_indices
                    .get(&index)
                    .context("Missing tool start")?;
                (
                    json!({"tool_calls":[{"index":i,"function":{"arguments":data["delta"]["partial_json"]}}]}),
                    Value::Null,
                )
            }
            Some("content_block_delta") if data["delta"]["text"].is_string() => {
                (json!({"content":data["delta"]["text"]}), Value::Null)
            }
            Some("content_block_delta") if data["delta"]["thinking"].is_string() => (
                json!({"reasoning_content":data["delta"]["thinking"]}),
                Value::Null,
            ),
            Some("message_delta") => (json!({}), json!(finish(&data["delta"]["stop_reason"]))),
            Some("message_stop") => {
                self.done = true;
                return Ok("data: [DONE]\n\n".into());
            }
            _ => return Ok(String::new()),
        };
        let mut chunk = json!({"object":"chat.completion.chunk","model":self.model,"id":self.id,"created":timestamp(),"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
        if !reason.is_null() {
            let n = |k: &str| {
                data["usage"][k]
                    .as_u64()
                    .or_else(|| self.usage[k].as_u64())
                    .unwrap_or_default()
            };
            let (i, o) = (n("input_tokens"), n("output_tokens"));
            chunk["usage"] = json!({"prompt_tokens":i,"completion_tokens":o,"total_tokens":i.saturating_add(o),"cache_read_input_tokens":n("cache_read_input_tokens"),"cache_creation_input_tokens":n("cache_creation_input_tokens")});
        }
        Ok(format!("data: {chunk}\n\n"))
    }
    fn claude_delta(&mut self, data: &Value, done: bool) -> Result<String> {
        let mut out = String::new();
        let mut send = |name: &str, mut obj: Value| {
            obj["type"] = name.into();
            out.push_str(&format!("event: {name}\ndata: {obj}\n\n"))
        };
        if !self.started {
            self.started = true;
            send(
                "message_start",
                json!({"message":{"id":self.id,"type":"message","model":self.model,"role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":0,"output_tokens":0}}}),
            );
        }
        let choice = &data["choices"][0];
        if let Some(s) = choice["delta"]["content"]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            if !self.text {
                send(
                    "content_block_start",
                    json!({"index":0,"content_block":{"type":"text","text":""}}),
                );
                self.text = true;
            }
            send(
                "content_block_delta",
                json!({"index":0,"delta":{"type":"text_delta","text":s}}),
            );
        }
        // Parallel OpenAI calls can interleave. Anthropic content blocks are consecutive.
        self.tools.add(&choice["delta"]["tool_calls"])?;
        if choice["finish_reason"].is_string() {
            self.finish = Some(if choice["finish_reason"] == "stop" {
                "end_turn"
            } else {
                finish(&choice["finish_reason"])
            })
        }
        if data["usage"].is_object() {
            self.usage = data["usage"].clone()
        }
        if done {
            if self.text {
                send("content_block_stop", json!({"index":0}));
            }
            for (offset, call) in self.tools.items.values().enumerate() {
                let i = offset + usize::from(self.text);
                ensure!(
                    !call.id.is_empty() && !call.name.is_empty(),
                    "Missing function or id"
                );
                let args = if call.arguments.is_empty() {
                    "{}"
                } else {
                    &call.arguments
                };
                ensure!(
                    serde_json::from_str::<Value>(args)?.is_object(),
                    "Invalid tool arguments"
                );
                send(
                    "content_block_start",
                    json!({"index":i,"content_block":{"type":"tool_use","id":call.id,"name":call.name,"input":{}}}),
                );
                send(
                    "content_block_delta",
                    json!({"index":i,"delta":{"type":"input_json_delta","partial_json":args}}),
                );
                send("content_block_stop", json!({"index":i}));
            }
            let reason = self.finish.unwrap_or(if self.tools.items.is_empty() {
                "end_turn"
            } else {
                "tool_use"
            });
            send(
                "message_delta",
                json!({"delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"input_tokens":self.usage["prompt_tokens"].as_u64().unwrap_or_default(),"output_tokens":self.usage["completion_tokens"].as_u64().unwrap_or_default(),"cache_read_input_tokens":self.usage["prompt_tokens_details"]["cached_tokens"]}}),
            );
            send("message_stop", json!({}));
            self.done = true;
        }
        Ok(out)
    }
}
pub async fn response(r: reqwest::Response, from: Format, model: &str, stream: bool) -> Response {
    if !stream {
        return match r
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| convert(v, from, model).ok())
        {
            Some(v) => Json(v).into_response(),
            None => error(StatusCode::BAD_GATEWAY, "Invalid response from upstream"),
        };
    }
    let mut events = Events::new(from, model);
    let mut chunks = r.bytes_stream();
    let output = async_stream::stream! {
        let mut buffer=vec![];
        while let Some(chunk)=chunks.next().await{
            let chunk=match chunk{Ok(b)=>b,Err(e)=>{yield Err(std::io::Error::other(e));return;}};
            for byte in chunk{
                if byte!=b'\n'{
                    if buffer.len()>=4*1024*1024 {yield Err(std::io::Error::other("SSE line too long"));return}
                    buffer.push(byte);
                    continue
                }
                let result=std::str::from_utf8(&buffer).ok().and_then(|line|events.event(line).ok());
                buffer.clear();
                match result{
                    Some(s) if !s.is_empty()=>yield Ok(Bytes::from(s)),
                    None=>{yield Err(std::io::Error::other("Invalid SSE event"));return}
                    _=>{}
                }
                if events.done{return}
            }
        }
        // Some providers close cleanly after a final choice, without [DONE].
        if events.from==Format::Openai && events.finish.is_some() && buffer.is_empty()
            && let Ok(end)=events.event("data: [DONE]"){
            yield Ok(Bytes::from(end));
            return;
        }
        yield Err(std::io::Error::other("Upstream stream interrupted"));
    };
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(Body::from_stream(output))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn image_and_tools_round_trip() -> Result<()> {
        let src = json!({"tools":[{"type":"function","function":{"name":"calc","description":"sum","parameters":{"type":"object"}}}],"tool_choice":{"type":"function","function":{"name":"calc"}},"messages":[
            {"role":"user","content":[{"type":"text","text":"sum"},{"type":"image_url","image_url":{"url":"data:image/png;base64,YQ=="}}]},
            {"role":"assistant","content":null,"tool_calls":[{"id":"abc","type":"function","function":{"name":"calc","arguments":"{\"n\":3}"}}]},
            {"role":"tool","tool_call_id":"abc","content":"3"}]});
        let a = request(&src, Format::Anthropic)?;
        assert_eq!(a["messages"][1]["content"][0]["input"]["n"], 3);
        assert_eq!(
            a["messages"][0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        let o = request(&a, Format::Openai)?;
        assert_eq!(o["messages"], src["messages"]);
        assert_eq!(o["tools"], src["tools"]);
        assert_eq!(o["tool_choice"], src["tool_choice"]);
        let v = convert(
            json!({"choices":[{"finish_reason":"tool_calls","message":src["messages"][1]}]}),
            Format::Openai,
            "m",
        )?;
        assert_eq!(v["stop_reason"], "tool_use");
        assert_eq!(
            convert(v, Format::Anthropic, "m")?["choices"][0]["message"],
            src["messages"][1]
        );
        Ok(())
    }
    #[test]
    fn interleaved_tools_and_trailing_usage() -> Result<()> {
        let mut open = Events::new(Format::Openai, "test");
        let mut anth = Events::new(Format::Anthropic, "test");
        let mut output = String::new();
        for data in [
            json!({"choices":[{"delta":{"content":"checking"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"get","arguments":"{\"n\":"}},{"index":1,"id":"b","function":{"name":"sum","arguments":"{}"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":8,"completion_tokens":3}}),
        ] {
            output += &open.event(&format!("data: {data}"))?;
        }
        output += &open.event("data: [DONE]")?;
        let mut reverse = String::new();
        for line in output.lines() {
            reverse += &anth.event(line)?;
        }
        assert!(reverse.contains("\"finish_reason\":\"tool_calls\""));
        assert!(reverse.contains("\"total_tokens\":11"));
        assert!(reverse.contains("\"index\":1"));
        assert!(reverse.ends_with("data: [DONE]\n\n"));
        Ok(())
    }
}
