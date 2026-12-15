// Adapters for Gemini and Ollama requests. Reuse forwarding and key policy.
use super::*;
use anyhow::{Context, bail};
use axum::{
    body::{Body, Bytes, to_bytes},
    extract::FromRequest,
};
use futures_util::StreamExt;
pub fn routes() -> Router<App> {
    let mut r = Router::new()
        .route("/api/v1/antigravity", post(chat))
        .route(
            "/api/tags",
            get(|| async { Json(billing::PUBLIC["ollamaModels"].clone()) }),
        )
        .route("/api/chat", post(chat));
    for path in ["/v1beta/models", "/api/v1beta/models"] {
        r = r.route(path, get(tags));
    }
    for path in [
        "/v1beta/models/{*path}",
        "/api/v1beta/models/{*path}",
        "/v1/api/chat",
        "/api/v1/api/chat",
    ] {
        r = r.route(path, post(chat));
    }
    for path in ["/v1/responses/{*path}", "/api/v1/responses/{*path}"] {
        r = r.route(path, post(proxy::forward));
    }
    r
}
async fn tags(State(app): State<App>, policy: Option<axum::Extension<keys::Policy>>) -> Response {
    let snapshot = match app.current().await {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let mut out = vec![];
    for m in visible_models(&snapshot, policy.as_deref()) {
        let Some(name) = m["id"].as_str() else {
            continue;
        };
        out.push(json!({"name":format!("models/{name}"),"displayName":name,"inputTokenLimit":m["context_length"],"supportedGenerationMethods":["generateContent","streamGenerateContent"]}));
    }
    Json(json!({"models":out})).into_response()
}
#[derive(Default)]
struct History {
    messages: Vec<Value>,
    pending: Vec<(String, String)>,
    serial: usize,
}
impl History {
    fn call(&mut self, call: &Value) -> Result<Value> {
        let name = call["name"].as_str().context("Missing function name")?;
        let args = call
            .get("args")
            .or_else(|| call.get("arguments"))
            .cloned()
            .unwrap_or(json!({}));
        ensure!(args.is_object(), "Invalid function arguments");
        self.serial += 1;
        let id = call["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("call_{}", self.serial));
        self.pending.push((name.to_owned(), id.clone()));
        Ok(json!({"type":"function","id":id,"function":{"name":name,"arguments":args.to_string()}}))
    }
    fn reply(&mut self, name: Option<&str>, id: Option<&str>, content: String) -> Result<()> {
        let pos = self
            .pending
            .iter()
            .position(|(n, i)| name.is_none_or(|x| x == n) && id.is_none_or(|x| x == i))
            .context("Unmatched function response")?;
        let (_, id) = self.pending.remove(pos);
        self.messages
            .push(json!({"role":"tool","tool_call_id":id,"content":content}));
        Ok(())
    }
    fn message(&mut self, role: &str, parts: Vec<Value>, calls: Vec<Value>) -> Result<()> {
        ensure!(
            calls.is_empty() || role == "assistant",
            "Only the model can invoke tools"
        );
        if parts.is_empty() && calls.is_empty() {
            return Ok(());
        }
        let content = if parts.iter().all(|p| p["type"] == "text") {
            json!(
                parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<String>()
            )
        } else {
            ensure!(role == "user", "Images require a user message");
            Value::Array(parts)
        };
        let mut msg = json!({"role":role,"content":content});
        if !calls.is_empty() {
            msg["tool_calls"] = calls.into();
        }
        self.messages.push(msg);
        Ok(())
    }
}
fn inline(mime: &str, data: &str) -> Result<Value> {
    ensure!(
        matches!(
            mime,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) && !data.is_empty(),
        "Unsupported inline image"
    );
    Ok(json!({"type":"image_url","image_url":{"url":format!("data:{mime};base64,{data}")}}))
}
pub fn gemini(input: &Value, model: &str, stream: bool) -> Result<Value> {
    let mut history = History::default();
    let system = input
        .get("systemInstruction")
        .or_else(|| input.get("system_instruction"));
    for (system, c) in system.into_iter().map(|s| (true, s)).chain(
        input["contents"]
            .as_array()
            .context("Expected contents")?
            .iter()
            .map(|c| (false, c)),
    ) {
        let role = if system {
            "system"
        } else if c["role"] == "model" {
            "assistant"
        } else {
            "user"
        };
        let mut parts = vec![];
        let mut calls = vec![];
        for p in c["parts"].as_array().context("Missing Gemini parts")? {
            if let Some(s) = p["text"].as_str() {
                parts.push(json!({"type":"text","text":s}));
            } else if let Some(img) = p.get("inlineData").or_else(|| p.get("inline_data")) {
                let mime = img["mimeType"]
                    .as_str()
                    .or(img["mime_type"].as_str())
                    .context("Missing image type")?;
                parts.push(inline(
                    mime,
                    img["data"].as_str().context("Missing image data")?,
                )?);
            } else if let Some(call) = p.get("functionCall").or_else(|| p.get("function_call")) {
                calls.push(history.call(call)?);
            } else if let Some(resp) = p
                .get("functionResponse")
                .or_else(|| p.get("function_response"))
            {
                ensure!(role == "user", "Invalid function response role");
                history.reply(
                    resp["name"].as_str(),
                    resp["id"].as_str(),
                    resp.get("response")
                        .context("Missing function result")?
                        .to_string(),
                )?;
            } else {
                bail!("Unsupported Gemini part")
            }
        }
        history.message(role, parts, calls)?;
    }
    let mut body = json!({"model":model,"messages":history.messages,"stream":stream});
    let mut defs = Vec::new();
    for group in input["tools"].as_array().into_iter().flatten() {
        let decls = group["functionDeclarations"]
            .as_array()
            .or(group["function_declarations"].as_array())
            .context("Expected function declarations")?;
        for function in decls {
            let name = function["name"].as_str().context("Missing function name")?;
            let mut schema = function
                .get("parameters")
                .or_else(|| function.get("parametersJsonSchema"))
                .cloned()
                .unwrap_or(json!({"type":"object","properties":{}}));
            normalize_types(&mut schema);
            defs.push(json!({"type":"function","function":{"name":name,"description":function["description"].as_str().unwrap_or_default(),"parameters":schema}}));
        }
    }
    let config = &input["toolConfig"]["functionCallingConfig"];
    if let Some(allowed) = config["allowedFunctionNames"].as_array() {
        defs.retain(|d| allowed.contains(&d["function"]["name"]));
        ensure!(!defs.is_empty(), "No matching allowed functions");
    }
    if !defs.is_empty() {
        body["tools"] = defs.into();
    }
    if let Some(mode) = config["mode"].as_str() {
        body["tool_choice"] = match mode {
            "ANY" => json!("required"),
            "NONE" => json!("none"),
            "AUTO" => json!("auto"),
            _ => bail!("Unsupported Gemini tool choice"),
        };
    }
    for (key, field) in [
        ("temperature", "temperature"),
        ("topP", "top_p"),
        ("maxOutputTokens", "max_tokens"),
        ("stopSequences", "stop"),
    ] {
        if let Some(v) = input["generationConfig"].get(key) {
            body[field] = v.clone();
        }
    }
    if input["generationConfig"]["responseMimeType"] == "application/json" {
        body["response_format"] = json!({"type":"json_object"});
    }
    Ok(body)
}
fn normalize_types(schema: &mut Value) {
    if let Some(t) = schema["type"].as_str() {
        schema["type"] = json!(t.to_ascii_lowercase());
    }
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for p in props.values_mut() {
            normalize_types(p)
        }
    }
    if let Some(items) = schema.get_mut("items") {
        normalize_types(items)
    }
}
pub fn ollama(input: &Value) -> Result<Value> {
    let mut history = History::default();
    for m in input["messages"].as_array().context("Missing messages")? {
        let role = m["role"].as_str().context("Missing role")?;
        let content = m["content"].as_str().unwrap_or_default();
        if role == "tool" {
            history.reply(
                m["tool_name"].as_str(),
                m["tool_call_id"].as_str(),
                content.into(),
            )?;
            continue;
        }
        let mut parts = vec![json!({"type":"text","text":content})];
        for img in m["images"].as_array().into_iter().flatten() {
            let data = img.as_str().context("Invalid image")?;
            let mime = if data.starts_with("iVBOR") {
                "image/png"
            } else if data.starts_with("R0lGOD") {
                "image/gif"
            } else if data.starts_with("UklGR") {
                "image/webp"
            } else {
                "image/jpeg"
            };
            parts.push(inline(mime, data)?);
        }
        let mut calls = vec![];
        for call in m["tool_calls"].as_array().into_iter().flatten() {
            calls.push(history.call(&call["function"])?);
        }
        history.message(role, parts, calls)?;
    }
    let mut v = json!({"model":input["model"],"messages":history.messages,"stream":input["stream"].as_bool().unwrap_or(true)});
    for (key, field) in [
        ("temperature", "temperature"),
        ("top_p", "top_p"),
        ("num_predict", "max_tokens"),
        ("stop", "stop"),
        ("seed", "seed"),
    ] {
        if let Some(option) = input["options"].get(key) {
            v[field] = option.clone()
        }
    }
    if let Some(tools) = input.get("tools") {
        v["tools"] = tools.clone()
    }
    if input["format"] == "json" {
        v["response_format"] = json!({"type":"json_object"})
    } else if input["format"].is_object() {
        v["response_format"] = json!({"type":"json_schema","json_schema":{"name":"response","schema":input["format"]}});
    }
    Ok(v)
}
#[derive(Default)]
struct Reply {
    calls: translate::ToolCalls,
    reason: Option<String>,
    usage: Value,
}
impl Reply {
    fn push(&mut self, v: &Value, stream: bool) -> Result<String> {
        ensure!(v.get("error").is_none(), "Upstream error");
        if v["usage"].is_object() {
            self.usage = v["usage"].clone()
        }
        let choice = &v["choices"][0];
        let message = &choice[if stream { "delta" } else { "message" }];
        self.calls.add(&message["tool_calls"])?;
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.reason = Some(reason.into())
        }
        Ok(message["content"].as_str().unwrap_or_default().into())
    }
    fn render(&self, model: &str, gemini: bool, text: &str, done: bool) -> Result<Value> {
        let calls = if done { self.calls.complete()? } else { vec![] };
        let reason = self.reason.as_deref().unwrap_or(if calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        });
        let usage = &self.usage;
        if gemini {
            let mut parts = vec![];
            if !text.is_empty() || calls.is_empty() {
                parts.push(json!({"text":text}))
            }
            for mut call in calls {
                if call["id"] == "" {
                    call.as_object_mut().unwrap().remove("id");
                }
                parts.push(json!({"functionCall":call}))
            }
            let mut item = json!({"content":{"role":"model","parts":parts},"index":0});
            if done {
                item["finishReason"] = json!(match reason {
                    "length" => "MAX_TOKENS",
                    "content_filter" => "SAFETY",
                    _ => "STOP",
                });
            }
            let mut out = json!({"candidates":[item],"modelVersion":model});
            if done && usage.is_object() {
                out["usageMetadata"] = json!({"promptTokenCount":usage["prompt_tokens"],"candidatesTokenCount":usage["completion_tokens"],"totalTokenCount":usage["total_tokens"],"cachedContentTokenCount":usage["prompt_tokens_details"]["cached_tokens"]});
            }
            Ok(out)
        } else {
            let mut out = json!({"model":model,"created_at":chrono::Utc::now(),"message":{"role":"assistant","content":text},"done":done});
            if !calls.is_empty() {
                out["message"]["tool_calls"]=calls.into_iter().enumerate().map(|(i,c)|json!({"function":{"index":i,"name":c["name"],"arguments":c["args"]}})).collect();
            }
            if done {
                out["done_reason"] = json!(if reason == "tool_calls" {
                    "stop"
                } else {
                    reason
                });
                out["prompt_eval_count"] = usage["prompt_tokens"].clone();
                out["eval_count"] = usage["completion_tokens"].clone();
            }
            Ok(out)
        }
    }
    fn chunk(&self, model: &str, google: bool, text: &str, done: bool) -> std::io::Result<Bytes> {
        let value = self
            .render(model, google, text, done)
            .map_err(std::io::Error::other)?;
        Ok(Bytes::from(if google {
            format!("data: {value}\n\n")
        } else {
            format!("{value}\n")
        }))
    }
}
// Cloud Code emits the finish event immediately. A later usage-only frame
// carries its own empty candidate, without duplicating the tool calls.
#[derive(Default)]
struct CloudReply {
    id: Option<String>,
    model: String,
    finished: bool,
    sent_usage: bool,
}
fn cloud_usage(usage: &Value) -> Value {
    fn count(v: &Value) -> u64 {
        v.as_u64()
            .or_else(|| v.as_str()?.parse().ok())
            .unwrap_or_default()
    }
    let prompt = count(&usage["prompt_tokens"]).max(count(&usage["input_tokens"]));
    let completion = count(&usage["completion_tokens"]).max(count(&usage["output_tokens"]));
    let thoughts = count(&usage["completion_tokens_details"]["reasoning_tokens"])
        .max(count(&usage["output_tokens_details"]["reasoning_tokens"]));
    let cached = count(&usage["prompt_tokens_details"]["cached_tokens"])
        .max(count(&usage["input_tokens_details"]["cached_tokens"]));
    let total = count(&usage["total_tokens"]);
    let mut out = json!({"promptTokenCount":prompt,"candidatesTokenCount":completion.saturating_sub(thoughts),"totalTokenCount":if total==0{prompt.saturating_add(completion)}else{total}});
    if cached != 0 {
        out["cachedContentTokenCount"] = cached.into();
    }
    if thoughts != 0 {
        out["thoughtsTokenCount"] = thoughts.into();
    }
    out
}
impl CloudReply {
    fn event(&mut self, reply: &mut Reply, frame: &Value, text: &str) -> Result<Option<Bytes>> {
        let choice = &frame["choices"][0];
        let done = choice["finish_reason"].is_string();
        let usage_only =
            choice.is_null() && self.finished && frame["usage"].is_object() && !self.sent_usage;
        if choice.is_null() && !usage_only {
            return Ok(None);
        }
        let id = self.id.get_or_insert_with(|| {
            frame["id"]
                .as_str()
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("resp_{}", chrono::Utc::now().timestamp_millis()))
        });
        if self.model.is_empty() {
            self.model = frame["model"].as_str().unwrap_or_default().to_owned();
        }
        let mut parts = vec![];
        let delta = &choice["delta"];
        if let Some(t) = ["reasoning_content", "reasoning"]
            .iter()
            .find_map(|k| delta[*k].as_str().filter(|s| !s.is_empty()))
        {
            parts.push(json!({"thought":true,"text":t}));
        }
        if !text.is_empty() {
            parts.push(json!({"text":text}));
        }
        if done {
            self.finished = true;
            for call in std::mem::take(&mut reply.calls).complete()? {
                parts.push(json!({"functionCall":{"name":call["name"],"args":call["args"]}}));
            }
        }
        if parts.is_empty() {
            if !done && !usage_only {
                return Ok(None);
            }
            parts.push(json!({"text":""}));
        }
        let mut candidate = json!({"content":{"role":"model","parts":parts}});
        if done {
            candidate["finishReason"] = json!(match reply.reason.as_deref() {
                Some("length") => "MAX_TOKENS",
                Some("content_filter") => "SAFETY",
                _ => "STOP",
            });
        }
        let mut response =
            json!({"candidates":[candidate],"modelVersion":self.model,"responseId":id});
        if reply.usage.is_object() && !self.sent_usage {
            response["usageMetadata"] = cloud_usage(&reply.usage);
            self.sent_usage = true;
        }
        Ok(Some(Bytes::from(format!(
            "data: {}\n\n",
            json!({"response":response})
        ))))
    }
}
pub(crate) async fn chat(State(app): State<App>, mut request: Request) -> Response {
    let p = request.extensions_mut().remove::<keys::Policy>();
    let path = request.uri().path().to_string();
    let Ok(Json(input)) = Json::<Value>::from_request(request, &()).await else {
        return bad("Invalid JSON");
    };
    let cloud = path == "/api/v1/antigravity";
    let google = cloud || path.contains("/v1beta/");
    let mut body = if cloud {
        let Some(model) = input["model"].as_str().filter(|s| !s.is_empty()) else {
            return bad("Missing model");
        };
        match gemini(&input["request"], model, true) {
            Ok(v) => v,
            Err(e) => return bad(e),
        }
    } else if google {
        let Some((_, suffix)) = path.split_once("/models/") else {
            return bad("Missing Gemini method");
        };
        let (model, action) = suffix
            .rsplit_once(':')
            .filter(|(_, a)| {
                matches!(
                    *a,
                    "generateContent" | "streamGenerateContent" | "countTokens"
                )
            })
            .unwrap_or((suffix, "generateContent"));
        if model.is_empty() {
            return bad("Missing Gemini model");
        }
        if action == "countTokens" {
            let model = model.to_owned();
            return match tokio::task::spawn_blocking(move || native::tokens::gemini(&model, &input))
                .await
            {
                Ok(n) => Json(json!({"totalTokens":n})).into_response(),
                Err(e) => internal(e.into()),
            };
        }
        let stream = action == "streamGenerateContent";
        match gemini(&input, model, stream) {
            Ok(b) => b,
            Err(e) => return bad(e),
        }
    } else {
        match ollama(&input) {
            Ok(v) => v,
            Err(e) => return bad(e),
        }
    };
    let stream = body["stream"] == true;
    let model = body["model"].as_str().unwrap_or_default().to_string();
    if stream {
        body["stream_options"] = json!({"include_usage":true})
    }
    let mut req = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    if let Some(p) = p {
        req.extensions_mut().insert(p);
    }
    let r = proxy::forward(State(app), req).await;
    if path == "/api/v1/api/chat" || !r.status().is_success() {
        return r;
    }
    if !stream {
        let v = to_bytes(r.into_body(), 32 * 1024 * 1024)
            .await
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        return match v {
            Some(v) if v["choices"][0]["message"].is_object() => {
                let mut reply = Reply::default();
                match reply
                    .push(&v, false)
                    .and_then(|text| reply.render(&model, google, &text, true))
                {
                    Ok(value) => Json(value).into_response(),
                    Err(_) => error(StatusCode::BAD_GATEWAY, "Invalid response from upstream"),
                }
            }
            _ => error(StatusCode::BAD_GATEWAY, "Invalid provider response"),
        };
    }
    let mut input = r.into_body().into_data_stream();
    let out = async_stream::try_stream! {
        let mut buf=vec![];
        let mut reply=Reply::default();
        let mut cloud_reply=CloudReply::default();
        while let Some(chunk)=input.next().await{
            let chunk=chunk.map_err(std::io::Error::other)?;
            for line in chunk.split_inclusive(|b|*b==b'\n'){
                buf.extend_from_slice(line);
                if buf.len()>4*1024*1024{Err(std::io::Error::other("SSE line too long"))?}
                if buf.last()!=Some(&b'\n'){continue}
                if let Some(data)=buf.strip_prefix(b"data:") {
                    let data=data.trim_ascii();
                    if data==b"[DONE]"{
                        if !cloud {yield reply.chunk(&model,google,"",true)?;}
                        return
                    }
                    if !data.is_empty(){
                        let value:Value=serde_json::from_slice(data).map_err(std::io::Error::other)?;
                        let text=reply.push(&value,true).map_err(std::io::Error::other)?;
                        if cloud {
                            if let Some(event)=cloud_reply.event(&mut reply,&value,&text).map_err(std::io::Error::other)?{yield event;}
                        }else if !text.is_empty(){yield reply.chunk(&model,google,&text,false)?;}
                    }
                }
                buf.clear();
            }
        }
        if reply.reason.is_none()||!buf.is_empty(){Err(std::io::Error::other("Incomplete event stream"))?}
        if !cloud {yield reply.chunk(&model,google,"",true)?;}
    };
    let content = if google {
        "text/event-stream"
    } else {
        "application/x-ndjson"
    };
    (
        [(axum::http::header::CONTENT_TYPE, content)],
        Body::from_stream(out.map(|v: std::io::Result<Bytes>| v)),
    )
        .into_response()
}
