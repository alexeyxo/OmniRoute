//! Each socket has a single writer. A POST is acknowledged only after send
//! completes, and the registry never owns credentials or a client response.
use super::*;
use anyhow::ensure;
use axum::body::{Body, Bytes};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest},
};

#[derive(Default)]
pub(crate) struct FalSockets {
    senders: Mutex<BTreeMap<String, mpsc::Sender<Command>>>,
    pub(super) files: Mutex<artifacts::Files>,
}
enum Command {
    Send(Value, oneshot::Sender<u16>),
    Close(oneshot::Sender<String>),
}
pub(super) fn realtime(d: &Value) -> Option<(String, Value, jsonschema::Validator)> {
    let ext = &d["openapi"]["x-fal-realtime"];
    let (path, mut schema) = if d["endpoint_id"] == "fal-ai/fast-lcm-diffusion"
        && (ext.is_null() || ext == &json!({}))
    {
        let mut spec: Value = serde_json::from_str(include_str!(
            "../../../../../open-sse/handlers/fal/realtimeSchema.json"
        ))
        .ok()?;
        let mut schema = spec["schema"].take();
        schema["components"] = spec["components"].take();
        ("/realtime", schema)
    } else {
        (ext["path"].as_str()?, ext["input_schema"].clone())
    };
    if schema.as_object()?.is_empty()
        || path.len() < 2
        || !path.starts_with('/')
        || path.contains("//")
        || !path
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'/'))
    {
        return None;
    }
    let full = endpoint(&format!("{}{path}", string(&d["endpoint_id"])))?;
    if schema.get("components").is_none() {
        schema["components"] = d["openapi"]["components"].clone()
    }
    let validator = jsonschema::validator_for(&schema).ok()?;
    Some((full, schema, validator))
}
fn expired() -> Response {
    plain(
        410,
        "Fal realtime session expired or belongs to another worker",
    )
}
pub(super) async fn action(
    app: &App,
    mut job: Value,
    method: Method,
    input: &Value,
) -> Result<Response> {
    let id = string(&job["id"]).to_owned();
    let tx = app
        .server
        .as_ref()
        .unwrap()
        .fal
        .senders
        .lock()
        .await
        .get(&id)
        .cloned();
    if method == Method::POST {
        if input.as_object().is_none_or(|o| o.len() != 1)
            || !input["input"].is_object()
            || relay::guard::detections(&json!({"prompt":input["input"].to_string()})).is_some()
        {
            return Ok(plain(400, "Invalid fal input"));
        }
        let Some(tx) = tx else { return Ok(expired()) };
        let (done, ack) = oneshot::channel();
        if tx
            .try_send(Command::Send(input["input"].clone(), done))
            .is_err()
        {
            return Ok(plain(409, "Fal connection busy"));
        }
        match ack.await {
            Ok(200) => (),
            Ok(400) => return Ok(plain(400, "Invalid fal input")),
            Ok(409) => return Ok(plain(409, "The previous Fal invocation has not ended")),
            _ => return Ok(expired()),
        }
    } else if method == Method::DELETE {
        if let Some(tx) = tx {
            let (done, ack) = oneshot::channel();
            if tx.send(Command::Close(done)).await.is_ok() {
                job["status"] = json!(ack.await.unwrap_or_else(|_| "SUBMISSION_UNKNOWN".into()));
            }
        } else if job["status"] != "SUBMISSION_UNKNOWN" {
            job["status"] = json!("CLOSED");
            save(app, "falJobs", &id, &job).await?;
        }
    }
    Ok(Json(json!({"id":id,"status":job["status"]})).into_response())
}
fn encode(http: bool, v: &Value) -> Result<Message> {
    Ok(if http {
        Message::Text(v.to_string().into())
    } else {
        Message::Binary(rmp_serde::to_vec_named(v)?.into())
    })
}
pub(super) fn event(name: &str, data: Value) -> Bytes {
    let prefix = if name == "message" {
        String::new()
    } else {
        format!("event: {name}\n")
    };
    Bytes::from(format!("{prefix}data: {data}\n\n"))
}

#[derive(Default)]
struct Reply {
    pending: bool,
    start: Option<Value>,
    data: Vec<u8>,
    size: usize,
    events: crate::native::events::Events,
}
impl Reply {
    fn header<'a>(start: &'a Value, name: &str) -> Option<&'a str> {
        start["headers"]
            .as_object()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))?
            .1
            .as_str()
    }
    fn parse(
        &mut self,
        frame: Message,
        job: &str,
        files: &mut artifacts::Files,
    ) -> Result<Option<Bytes>> {
        ensure!(self.pending);
        let control = if let Message::Text(text) = &frame {
            serde_json::from_str::<Value>(text).unwrap_or_default()
        } else {
            Value::Null
        };
        let status = || {
            control["status"]
                .as_u64()
                .filter(|s| (100..600).contains(s))
                .ok_or_else(|| anyhow::anyhow!("Invalid reply status"))
        };
        match control["type"].as_str() {
            Some("start") => {
                ensure!(
                    self.start.is_none()
                        && control["request_id"].is_string()
                        && control["headers"].is_object()
                );
                self.start = Some(
                    json!({"id":control["request_id"],"status":status()?,"headers":control["headers"]}),
                );
                Ok(Some(event("http-start", control)))
            }
            Some("end") => {
                let mut start = self
                    .start
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("Missing response start"))?;
                ensure!(start["id"] == control["request_id"]);
                let failed = status()? >= 400 || start["status"].as_u64().unwrap() >= 400;
                let mime = Self::header(&start, "content-type")
                    .filter(|s| !s.is_empty())
                    .unwrap_or("application/octet-stream");
                let streaming = mime.contains("text/event-stream");
                let mut out = if streaming {
                    self.events.finish()?;
                    json!({})
                } else if mime.starts_with("text/")
                    || mime.starts_with("application/json")
                    || mime.split(';').next().unwrap_or("").ends_with("+json")
                {
                    let text = || json!(String::from_utf8_lossy(&self.data));
                    normalize(if mime.contains("json") {
                        serde_json::from_slice(&self.data).unwrap_or_else(|_| text())
                    } else {
                        text()
                    })
                } else {
                    let name = Self::header(&start, "content-disposition")
                        .and_then(|v| v.split_once("filename="))
                        .map(|(_, v)| {
                            v.trim_start_matches('"')
                                .split(['"', ';'])
                                .next()
                                .unwrap_or_default()
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or("fal-output");
                    let url = files.put(job, std::mem::take(&mut self.data), mime, name);
                    let file = json!({"url": url, "file_name": name, "content_type": mime});
                    json!({"output":{"file":file},"artifacts":[{"path":"$.file","url":url,"file_name":name,"content_type":mime}]})
                };
                start
                    .as_object_mut()
                    .unwrap()
                    .extend(control.as_object().unwrap().clone());
                out["http"] = start;
                if !streaming {
                    out["partial"] = json!(false);
                }
                if failed {
                    out["error"] = json!("Fal upstream HTTP response failed")
                }
                self.data.clear();
                self.size = 0;
                self.pending = false;
                Ok(Some(event(
                    if failed {
                        "error"
                    } else if streaming {
                        "http-end"
                    } else {
                        "final"
                    },
                    out,
                )))
            }
            _ => {
                let Some(start) = &self.start else {
                    anyhow::bail!("Body outside response")
                };
                self.size += frame.len();
                ensure!(self.size <= 32 * 1024 * 1024);
                if Self::header(start, "content-type")
                    .is_some_and(|m| m.contains("text/event-stream"))
                {
                    let mut bytes = Vec::new();
                    for (name, raw) in self.events.push(&frame.into_data())? {
                        let data = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
                        bytes.extend(event(&name, data));
                    }
                    return Ok((!bytes.is_empty()).then(|| Bytes::from(bytes)));
                }
                self.data.extend(frame.into_data());
                Ok(None)
            }
        }
    }
}
pub(super) async fn open(
    app: &App,
    session: &Session,
    mut job: Value,
    path: &str,
    validator: jsonschema::Validator,
    input: &Value,
) -> Result<Response> {
    let id = string(&job["id"]).to_owned();
    let http = job["transport"] == "http-websocket";
    let host = if http { "ws.fal.run" } else { "fal.run" };
    let address = if let Some(port) = &session.fixture {
        format!("ws://127.0.0.1:{}/{host}/{path}", port.0.0)
    } else {
        format!("wss://{host}/{path}")
    };
    let mut request = address.into_client_request()?;
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Key {}", session.account.secret).parse()?,
    );
    let (mut socket, _) = tokio::time::timeout(
        Duration::from_secs(15),
        connect_async_with_config(
            request,
            Some(
                tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                    .max_message_size(Some(32 * 1024 * 1024))
                    .max_frame_size(Some(32 * 1024 * 1024)),
            ),
            false,
        ),
    )
    .await??;
    let limit = Duration::from_secs(45);
    tokio::time::timeout(limit, socket.send(encode(http, input)?)).await??;
    save(app, "falJobs", &id, &job).await?;
    let (tx, mut rx) = mpsc::channel(4);
    let (output, mut events) = mpsc::channel::<Bytes>(2);
    app.server
        .as_ref()
        .unwrap()
        .fal
        .senders
        .lock()
        .await
        .insert(id.clone(), tx);
    let worker = app.clone();
    let key = id.clone();
    tokio::spawn(async move {
        let mut reply = Reply {
            pending: http,
            ..Default::default()
        };
        let mut close = None;
        let mut deadline = tokio::time::Instant::now() + limit;
        let registry = &worker.server.as_ref().unwrap().fal;
        let result: Result<()> = async {
            loop {
                tokio::select! {
                    _ = output.closed() => break,
                    _ = tokio::time::sleep_until(deadline), if reply.pending => anyhow::bail!("Socket timeout"),
                    cmd = rx.recv() => match cmd {
                        None => break,
                        Some(Command::Close(done)) => {
                            close = Some(done);
                            break;
                        }
                        Some(Command::Send(v, done)) => {
                            if done.is_closed() { continue; }
                            let code = if !validator.is_valid(&v) {
                                400
                            } else if reply.pending {
                                409
                            } else {
                                tokio::time::timeout(limit, socket.send(encode(http, &v)?)).await??;
                                deadline = tokio::time::Instant::now() + limit;
                                reply.pending = http;
                                200
                            };
                            let _ = done.send(code);
                        }
                    },
                    msg = socket.next() => {
                        let Some(frame) = msg else { break };
                        let frame = frame?;
                        match frame {
                            Message::Close(_) => break,
                            Message::Text(_) | Message::Binary(_) => {
                                let chunk = {
                                    let mut files = registry.files.lock().await;
                                    if http {
                                        reply.parse(frame, &key, &mut files)?
                                    } else {
                                        let data = artifacts::realtime(&frame.into_data(), &key, &mut files)?;
                                        Some(event("message", data))
                                    }
                                };
                                if let Some(bytes) = chunk {
                                    tokio::time::timeout(limit, output.send(bytes)).await??;
                                }
                            }
                            _ => continue,
                        }
                    }
                }
            }
            Ok(())
        }.await;
        let uncertain = reply.pending || result.is_err();
        if uncertain {
            let _ = output.try_send(event(
                "error",
                json!({"error":"Fal connection lost","status":"SUBMISSION_UNKNOWN"}),
            ));
        }
        let state = if uncertain {
            "SUBMISSION_UNKNOWN"
        } else {
            "CLOSED"
        };
        job["status"] = json!(state);
        let _ = save(&worker, "falJobs", &key, &job).await;
        worker
            .server
            .as_ref()
            .unwrap()
            .fal
            .senders
            .lock()
            .await
            .remove(&key);
        if let Some(done) = close {
            let _ = done.send(state.into());
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), socket.close(None)).await;
    });
    let stream = async_stream::stream! {while let Some(bytes)=events.recv().await{yield Ok::<_,std::convert::Infallible>(bytes)}};
    Ok((
        [
            ("content-type", "text/event-stream"),
            ("cache-control", "no-store"),
            ("x-request-id", &id),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}
