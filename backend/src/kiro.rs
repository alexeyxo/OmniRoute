// Request and AWS EventStream adapters for Kiro OAuth connections.
use super::*;
use anyhow::{Context, bail};
use axum::body::{Body, Bytes};
use futures_util::StreamExt;
use uuid::Uuid;

pub const CREDITS: &str = "https://codewhisperer.us-east-1.amazonaws.com/getUserCredits";
pub fn credits(data: &Value) -> Option<Value> {
    let field = |camel: &str, snake: &str| {
        data.get(camel)
            .filter(|v| !v.is_null())
            .unwrap_or(&data[snake])
    };
    let left = field("remainingCredits", "remaining_credits").as_f64()?;
    let total = field("totalCredits", "total_credits").as_f64();
    let reset = field("resetDate", "reset_date");
    let percent = total
        .filter(|n| *n > 0.)
        .map_or(100., |n| (100. * left / n).clamp(0., 100.));
    Some(
        json!({"plan":field("subscriptionType","subscription_type").as_str().unwrap_or("unknown"),"credits":{
            "remaining":left,"total":total.unwrap_or(left),"used":total.map_or(0.,|n|(n-left).max(0.)),
            "unlimited":total.is_none_or(|n|n==0.),"resetDate":reset,"resetAt":reset,"remainingPercentage":percent
        }}),
    )
}
fn text(value: &Value) -> Result<String> {
    if let Some(v) = value.as_str() {
        return Ok(v.into());
    }
    if value.is_null() {
        return Ok(String::new());
    }
    let mut parts = Vec::new();
    for v in value.as_array().context("Expected message content")? {
        match v["type"].as_str() {
            Some("text" | "input_text" | "output_text") => {
                parts.push(v["text"].as_str().context("Invalid text block")?)
            }
            Some("tool_use" | "tool_result") => (),
            _ => bail!("Kiro expects text or tool blocks"),
        }
    }
    Ok(parts.join("\n"))
}
pub fn request(body: &Value, model: &str, profile: &str) -> Result<Value> {
    let mut history = vec![];
    let mut messages = body["messages"]
        .as_array()
        .context("Expected messages")?
        .clone();
    ensure!(!messages.is_empty(), "Empty messages");
    if let Some(sys) = body.get("system") {
        messages.insert(0, json!({"role":"system","content":sys}))
    }
    for msg in messages {
        let assistant = match msg["role"].as_str() {
            Some("assistant") => true,
            Some("user" | "developer" | "system" | "tool") => false,
            _ => bail!("Invalid message role"),
        };
        let key = if assistant {
            "assistantResponseMessage"
        } else {
            "userInputMessage"
        };
        if history.last().is_none_or(|v: &Value| v.get(key).is_none()) {
            history.push(if assistant {
                json!({(key):{"content":""}})
            } else {
                json!({(key):{"modelId":model,"content":""}})
            });
        }
        let item = &mut history.last_mut().unwrap()[key];
        let content = text(&msg["content"])?;
        if msg["role"] != "tool" && !content.trim().is_empty() {
            let prev = item["content"].as_str().unwrap_or_default();
            item["content"] = json!(format!("{prev}\n\n{content}").trim());
        }
        if assistant {
            let blocks = msg["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["type"] == "tool_use");
            for tc in msg["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(blocks)
            {
                let fun = tc.get("function").unwrap_or(tc);
                let name = fun["name"].as_str().context("Expected tool name")?;
                let mut input = fun
                    .get("arguments")
                    .or_else(|| fun.get("input"))
                    .cloned()
                    .unwrap_or(json!({}));
                if let Some(s) = input.as_str() {
                    input = serde_json::from_str(s).context("Invalid tool arguments")?
                }
                ensure!(input.is_object(), "Expected tool arguments object");
                let id = tc["id"]
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                item.as_object_mut()
                    .unwrap()
                    .entry("toolUses")
                    .or_insert(json!([]))
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"toolUseId":id,"name":name,"input":input}));
            }
        } else {
            let blocks = msg["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["type"] == "tool_result");
            for tc in blocks.chain((msg["role"] == "tool").then_some(&msg)) {
                let id = tc["tool_call_id"]
                    .as_str()
                    .or_else(|| tc["tool_use_id"].as_str())
                    .context("Missing tool call id")?;
                let results = &mut item["userInputMessageContext"]["toolResults"];
                if results.is_null() {
                    *results = json!([]);
                }
                results.as_array_mut().unwrap().push(json!({"toolUseId":id,"status":if tc["is_error"]==true{"error"}else{"success"},"content":[{"text":text(&tc["content"])?}]}));
            }
        }
    }
    if history.last().unwrap().get("userInputMessage").is_none() {
        history.push(json!({"userInputMessage":{"modelId":model,"content":"continue"}}))
    }
    for row in &mut history {
        if row["userInputMessage"]["content"] == "" {
            row["userInputMessage"]["content"] = json!("continue");
        }
        if row["assistantResponseMessage"]["content"] == "" {
            row["assistantResponseMessage"]["content"] = json!("...");
        }
    }
    let first = history[0]["userInputMessage"]["content"]
        .as_str()
        .unwrap_or_default();
    let seed = String::from_utf16_lossy(&first.encode_utf16().take(4000).collect::<Vec<_>>());
    let id = Uuid::new_v5(
        &Uuid::from_u128(0x34f7193f561d4050bc849547d953d6bf),
        seed.as_bytes(),
    );
    let mut current = history.pop().unwrap();
    let user = &mut current["userInputMessage"];
    user["origin"] = json!("AI_EDITOR");
    user["content"] = json!(format!(
        "[Context: Current time is {}]\n\n{}",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        user["content"].as_str().unwrap()
    ));
    let mut tools = vec![];
    for spec in body["tools"].as_array().into_iter().flatten() {
        let fun = spec.get("function").unwrap_or(spec);
        let name = fun["name"].as_str().context("Expected tool name")?;
        let description = fun["description"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Tool: {name}"));
        let schema = fun
            .get("parameters")
            .or_else(|| fun.get("input_schema"))
            .cloned()
            .unwrap_or(json!({}));
        tools.push(json!({"toolSpecification":{"name":name,"description":description,"inputSchema":{"json":schema}}}));
    }
    if !tools.is_empty() {
        user["userInputMessageContext"]["tools"] = json!(tools);
    }
    let mut payload = json!({"conversationState":{"chatTriggerType":"MANUAL","conversationId":id.to_string(),"currentMessage":current,"history":history},"inferenceConfig":{"maxTokens":body.get("max_tokens").or_else(||body.get("max_completion_tokens")).and_then(Value::as_u64).unwrap_or(32000)}});
    if !profile.is_empty() {
        payload["profileArn"] = json!(profile);
    }
    for (key, out) in [("temperature", "temperature"), ("top_p", "topP")] {
        if body[key].is_number() {
            payload["inferenceConfig"][out] = body[key].clone();
        }
    }
    Ok(payload)
}

const MAX: usize = 16 * 1024 * 1024;
fn word(data: &[u8]) -> usize {
    u32::from_be_bytes(data[..4].try_into().unwrap()) as usize
}
fn take<'a>(buf: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (part, rest) = buf.split_at_checked(len).context("Invalid event header")?;
    *buf = rest;
    Ok(part)
}
fn decode(frame: &[u8]) -> Result<(String, Value)> {
    let end = frame.len() - 4;
    ensure!(
        crc32fast::hash(&frame[..end]) as usize == word(&frame[end..]),
        "Bad Kiro frame checksum"
    );
    let offset = 12 + word(&frame[4..]);
    ensure!(offset <= end, "Invalid header length");
    let mut headers = &frame[12..offset];
    let mut event = "";
    let mut class = "";
    while !headers.is_empty() {
        let len = take(&mut headers, 1)?[0] as usize;
        let name = std::str::from_utf8(take(&mut headers, len)?)?;
        let kind = take(&mut headers, 1)?[0];
        let size = match kind {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            9 => 16,
            6 | 7 => u16::from_be_bytes(take(&mut headers, 2)?.try_into()?) as usize,
            _ => bail!("Invalid event field"),
        };
        let value = take(&mut headers, size)?;
        match name {
            ":event-type" => event = std::str::from_utf8(value)?,
            ":message-type" => class = std::str::from_utf8(value)?,
            _ => (),
        }
    }
    ensure!(
        !matches!(class, "exception" | "error")
            && !event.is_empty()
            && !event.ends_with("Exception"),
        "Kiro upstream exception"
    );
    let value = if end == offset {
        Value::Null
    } else {
        serde_json::from_slice(&frame[offset..end])?
    };
    Ok((event.to_string(), value))
}

fn events(r: reqwest::Response) -> impl futures_util::Stream<Item = Result<(String, Value)>> {
    async_stream::try_stream! {
        let mut input=r.bytes_stream();
        let mut frame=Vec::new();
        let mut needed=12;
        while let Some(chunk)=input.next().await{
            let chunk=chunk?;
            let mut data=&chunk[..];
            while !data.is_empty(){
                let size=(needed-frame.len()).min(data.len());
                frame.extend_from_slice(&data[..size]);
                data=&data[size..];
                if frame.len()<needed{continue}
                if needed==12{
                    needed=word(&frame);
                    if !(16..=MAX).contains(&needed) || crc32fast::hash(&frame[..8])as usize!=word(&frame[8..]){
                        Err(anyhow::anyhow!("Bad Kiro prelude"))?;
                    }
                }else{
                    yield decode(&frame)?;
                    frame.clear();
                    needed=12;
                }
            }
        }
        if !frame.is_empty(){Err(anyhow::anyhow!("Truncated Kiro event"))?;}
    }
}
#[derive(Default)]
struct Completion {
    text: String,
    tools: Vec<(String, String, String)>,
    usage: Value,
    size: usize,
    stop: bool,
}
impl Completion {
    fn apply(&mut self, name: &str, payload: &Value) -> Result<Vec<Value>> {
        let data = payload.get(name).unwrap_or(payload);
        let mut deltas = vec![];
        match name {
            "assistantResponseEvent" | "codeEvent" => {
                if let Some(s) = data["content"].as_str().filter(|s| !s.is_empty()) {
                    self.size += s.len();
                    self.text.push_str(s);
                    deltas.push(json!({"content":s}));
                }
            }
            "toolUseEvent" => {
                for tool in data
                    .as_array()
                    .map_or(std::slice::from_ref(data), Vec::as_slice)
                {
                    let id = tool["toolUseId"].as_str().context("Missing Kiro tool id")?;
                    let idx = self
                        .tools
                        .iter()
                        .position(|(k, _, _)| k == id)
                        .unwrap_or(self.tools.len());
                    let new = idx == self.tools.len();
                    if new {
                        ensure!(idx < 128, "Too many Kiro tools");
                        let name = tool["name"].as_str().context("Missing tool name")?;
                        self.size += name.len() + id.len();
                        self.tools.push((id.into(), name.into(), String::new()));
                    }
                    let args = match &tool["input"] {
                        Value::String(s) => s.clone(),
                        Value::Null => String::new(),
                        v => v.to_string(),
                    };
                    self.size += args.len();
                    self.tools[idx].2.push_str(&args);
                    let mut tc = json!({"index":idx,"function":{"arguments":args}});
                    if new {
                        tc["id"] = json!(id);
                        tc["type"] = json!("function");
                        tc["function"]["name"] = json!(self.tools[idx].1);
                    }
                    deltas.push(json!({"tool_calls":[tc]}));
                }
            }
            "metricsEvent" => {
                let n = |key: &str| data[key].as_u64().unwrap_or_default();
                let (i, o) = (n("inputTokens"), n("outputTokens"));
                self.usage = json!({"prompt_tokens":i,"completion_tokens":o,"total_tokens":i.saturating_add(o),"cache_read_input_tokens":n("cacheReadTokens"),"cache_creation_input_tokens":n("cacheCreationTokens")});
            }
            "messageStopEvent" => self.stop = true,
            _ => (),
        }
        ensure!(self.size <= MAX, "Kiro response too large");
        Ok(deltas)
    }
    fn finish(&self, anthropic: bool) -> Result<&'static str> {
        ensure!(
            self.stop || !self.text.is_empty() || !self.tools.is_empty(),
            "Empty Kiro response"
        );
        for (_, _, s) in &self.tools {
            if !s.is_empty() {
                ensure!(
                    serde_json::from_str::<Value>(s)?.is_object(),
                    "Invalid tool input"
                );
            }
        }
        Ok(match (anthropic, self.tools.is_empty()) {
            (false, true) => "stop",
            (false, false) => "tool_calls",
            (true, true) => "end_turn",
            (true, false) => "tool_use",
        })
    }
    fn anthropic_usage(&self) -> Value {
        json!({"input_tokens":self.usage["prompt_tokens"].as_u64().unwrap_or(0),"output_tokens":self.usage["completion_tokens"].as_u64().unwrap_or(0),"cache_read_input_tokens":self.usage["cache_read_input_tokens"],"cache_creation_input_tokens":self.usage["cache_creation_input_tokens"]})
    }
    fn blocks(&self) -> Vec<Value> {
        let mut blocks = vec![];
        if !self.text.is_empty() {
            blocks.push(json!({"type":"text","text":self.text}))
        }
        for (id, name, args) in &self.tools {
            blocks.push(json!({"type":"tool_use","id":id,"name":name,"input":serde_json::from_str::<Value>(args).unwrap_or(json!({}))}));
        }
        blocks
    }
    fn result(&self, id: &str, model: &str, anthropic: bool) -> Result<Value> {
        let reason = self.finish(anthropic)?;
        if anthropic {
            return Ok(
                json!({"id":id,"type":"message","model":model,"role":"assistant","content":self.blocks(),"stop_reason":reason,"stop_sequence":null,"usage":self.anthropic_usage()}),
            );
        }
        let mut msg = json!({"role":"assistant","content":self.text});
        if !self.tools.is_empty() {
            msg["tool_calls"]=json!(self.tools.iter().map(|(id,name,args)|json!({"id":id,"type":"function","function":{"name":name,"arguments":if args.is_empty(){"{}"}else{args}}})).collect::<Vec<_>>());
        }
        Ok(
            json!({"id":id,"object":"chat.completion","model":model,"created":routing::timestamp(),"choices":[{"index":0,"message":msg,"finish_reason":reason}],"usage":self.usage}),
        )
    }
}
fn event(name: &str, mut v: Value) -> Bytes {
    v["type"] = json!(name);
    Bytes::from(format!("event: {name}\ndata: {v}\n\n"))
}
pub async fn response(
    r: reqwest::Response,
    model: &str,
    stream: bool,
    anthropic: bool,
) -> Response {
    let mut frames = Box::pin(events(r));
    let id = format!(
        "{}{}",
        if anthropic { "msg_" } else { "chatcmpl-" },
        Uuid::new_v4()
    );
    let mut state = Completion::default();
    if !stream {
        let result = async {
            while let Some(frame) = frames.next().await {
                let (name, data) = frame?;
                state.apply(&name, &data)?;
            }
            state.result(&id, model, anthropic)
        }
        .await;
        return match result {
            Ok(v) => Json(v).into_response(),
            Err(_) => error(StatusCode::BAD_GATEWAY, "Invalid Kiro event stream"),
        };
    }
    let model = model.to_string();
    let output = async_stream::try_stream! {
        let now=routing::timestamp();
        let chunk=|delta:Value,finish:Option<&str>,usage:&Value|{
            let mut obj=json!({"id":id,"model":model,"object":"chat.completion.chunk","created":now,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            if !usage.is_null(){obj["usage"]=usage.clone()}
            Bytes::from(format!("data: {obj}\n\n"))
        };
        let mut started=false;
        while let Some(frame)=frames.next().await{
            let (name,data)=frame?;
            let deltas=state.apply(&name,&data)?;
            if anthropic{
                if !started && !state.text.is_empty(){
                    yield event("message_start",json!({"message":{"id":id,"type":"message","role":"assistant","model":model,"content":[],"usage":state.anthropic_usage()}}));
                    yield event("content_block_start",json!({"index":0,"content_block":{"type":"text","text":""}}));
                    started=true;
                }
                for d in deltas{if let Some(text)=d.get("content"){yield event("content_block_delta",json!({"index":0,"delta":{"type":"text_delta","text":text}}));}}
            }else{
                if !started{yield chunk(json!({"role":"assistant"}),None,&Value::Null);started=true;}
                for d in deltas{yield chunk(d,None,&Value::Null);}
            }
        }
        let reason=state.finish(anthropic)?;
        if anthropic{
            if !started{yield event("message_start",json!({"message":{"id":id,"type":"message","role":"assistant","model":model,"content":[],"usage":state.anthropic_usage()}}));}
            else{yield event("content_block_stop",json!({"index":0}));}
            for (index,mut block) in state.blocks().into_iter().enumerate().skip(usize::from(started)){
                let args=block["input"].to_string();
                block["input"]=json!({});
                yield event("content_block_start",json!({"index":index,"content_block":block}));
                yield event("content_block_delta",json!({"index":index,"delta":{"type":"input_json_delta","partial_json":args}}));
                yield event("content_block_stop",json!({"index":index}));
            }
            yield event("message_delta",json!({"delta":{"stop_reason":reason,"stop_sequence":null},"usage":state.anthropic_usage()}));
            yield event("message_stop",json!({}));
        }else{
            yield chunk(json!({}),Some(reason),&state.usage);
            yield Bytes::from_static(b"data: [DONE]\n\n");
        }
    };
    fn to_body(s: impl futures_util::Stream<Item = Result<Bytes>> + Send + 'static) -> Body {
        Body::from_stream(s)
    }
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(to_body(output))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn credit_windows() {
        let v = credits(&json!({"remaining_credits":25,"totalCredits":200})).unwrap();
        assert_eq!(v["credits"]["remainingPercentage"], 12.5);
        assert_eq!(v["credits"]["used"], 175.);
        assert_eq!(
            credits(&json!({"remainingCredits":0})).unwrap()["credits"]["unlimited"],
            true
        );
        assert!(credits(&json!({})).is_none());
    }
    fn frame(kind: &str, data: Value) -> Vec<u8> {
        let mut header = vec![11];
        header.extend_from_slice(b":event-type");
        header.push(7);
        header.extend((kind.len() as u16).to_be_bytes());
        header.extend(kind.as_bytes());
        let payload = data.to_string();
        let mut frame = ((16 + header.len() + payload.len()) as u32)
            .to_be_bytes()
            .to_vec();
        frame.extend((header.len() as u32).to_be_bytes());
        frame.extend(crc32fast::hash(&frame).to_be_bytes());
        frame.extend(header);
        frame.extend(payload.as_bytes());
        frame.extend(crc32fast::hash(&frame).to_be_bytes());
        frame
    }
    fn mock(data: Vec<u8>, size: usize) -> reqwest::Response {
        let chunks = data
            .chunks(size)
            .map(|b| Ok::<_, std::io::Error>(Bytes::copy_from_slice(b)))
            .collect::<Vec<_>>();
        reqwest::Response::from(axum::http::Response::new(reqwest::Body::wrap_stream(
            futures_util::stream::iter(chunks),
        )))
    }
    #[test]
    fn history_and_tools() -> Result<()> {
        let body = json!({"messages":[{"role":"system","content":"A"},{"role":"user","content":"B"},{"role":"assistant","tool_calls":[{"id":"a","function":{"name":"sum","arguments":"{\"n\":2}"}}]},{"role":"tool","tool_call_id":"a","content":"2"}],"tools":[{"type":"function","function":{"name":"sum"}}],"top_p":0.8});
        let v = request(&body, "model", "profile")?;
        let c = &v["conversationState"];
        assert_eq!(c["history"][0]["userInputMessage"]["content"], "A\n\nB");
        assert_eq!(
            c["history"][1]["assistantResponseMessage"]["toolUses"][0]["input"]["n"],
            2
        );
        let ctx = &c["currentMessage"]["userInputMessage"]["userInputMessageContext"];
        assert_eq!(ctx["toolResults"][0]["toolUseId"], "a");
        assert_eq!(ctx["tools"][0]["toolSpecification"]["name"], "sum");
        assert_eq!(v["profileArn"], "profile");
        assert_eq!(v["inferenceConfig"]["topP"], 0.8);
        assert_eq!(
            c["conversationId"],
            request(&body, "model", "")?["conversationState"]["conversationId"]
        );
        Ok(())
    }
    #[tokio::test]
    async fn fragmented_events_and_usage() -> Result<()> {
        let bytes = [
            frame("assistantResponseEvent", json!({"content":"Привет"})),
            frame("codeEvent", json!({"content":"!"})),
            frame(
                "toolUseEvent",
                json!({"name":"sum","toolUseId":"a","input":"{\"n\":"}),
            ),
            frame("toolUseEvent", json!({"toolUseId":"a","input":"2}"})),
            frame("messageStopEvent", json!({})),
            frame(
                "metricsEvent",
                json!({"inputTokens":9,"outputTokens":4,"cacheReadTokens":3}),
            ),
        ]
        .concat();
        for anthropic in [false, true] {
            for stream in [false, true] {
                let r = response(
                    mock(bytes.clone(), if stream { 1 } else { 4096 }),
                    "model",
                    stream,
                    anthropic,
                )
                .await;
                assert_eq!(r.status(), 200);
                let raw = axum::body::to_bytes(r.into_body(), 100000).await?;
                let s = std::str::from_utf8(&raw)?;
                if stream {
                    assert!(s.contains("Привет"));
                    assert!(s.contains(if anthropic { "message_stop" } else { "[DONE]" }));
                } else {
                    let data: Value = serde_json::from_slice(&raw)?;
                    if anthropic {
                        assert_eq!(data["content"][1]["input"]["n"], 2);
                        assert_eq!(data["usage"]["output_tokens"], 4);
                    } else {
                        assert_eq!(data["choices"][0]["message"]["content"], "Привет!");
                        assert_eq!(data["usage"]["total_tokens"], 13);
                        assert_eq!(data["choices"][0]["finish_reason"], "tool_calls");
                    }
                }
            }
        }
        for index in [3, 9, 24, bytes.len() - 1, bytes.len()] {
            let mut broken = bytes.clone();
            if index == bytes.len() {
                broken.pop();
            } else {
                broken[index] ^= 1;
            }
            assert_eq!(
                response(mock(broken.clone(), 5), "model", false, false)
                    .await
                    .status(),
                502
            );
            let s = response(mock(broken, 3), "model", true, false).await;
            assert!(axum::body::to_bytes(s.into_body(), 100000).await.is_err());
        }
        Ok(())
    }
}
