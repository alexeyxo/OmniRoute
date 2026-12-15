//! Responses clients can use the same router over WebSocket. A turn goes
//! through a new guarded POST in memory. No internal token handoff or loopback HTTP.
use super::*;
use axum::{
    body::{Body, to_bytes},
    extract::{
        ConnectInfo,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use tower::ServiceExt;
const MAX: usize = 8 * 1024 * 1024;
type Sender = SplitSink<WebSocket, Message>;
type Peer = ConnectInfo<std::net::SocketAddr>;

pub(crate) async fn upgrade(
    State(app): State<App>,
    ws: WebSocketUpgrade,
    req: Request,
) -> Response {
    let (parts, _) = req.into_parts();
    let path = parts.uri.path().to_owned();
    let mut headers = HeaderMap::new();
    for (k, v) in &parts.headers {
        if matches!(
            k.as_str(),
            "host"
                | "origin"
                | "authorization"
                | "cookie"
                | "x-api-key"
                | "x-goog-api-key"
                | "x-session-id"
                | "x-omniroute-session-id"
                | "x-omniroute-lease-owner"
                | "x-omniroute-lease-generation"
                | "x-omniroute-connection"
                | "openai-beta"
                | "user-agent"
        ) {
            headers.append(k.clone(), v.clone());
        }
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/event-stream"),
    );
    let mut shutdown = app.server.as_ref().unwrap().shutdown.subscribe();
    let route = Router::new()
        .route(&path, post(proxy::forward))
        .layer(middleware::from_fn_with_state(app.clone(), authenticate))
        .with_state(app);
    let session = Session {
        route,
        path,
        headers,
        peer: parts.extensions.get::<Peer>().copied(),
        fixture: parts.extensions.get::<AudioFixturePort>().copied(),
    };
    ws.max_frame_size(MAX)
        .max_message_size(MAX)
        .on_upgrade(move |socket| async move {
            tokio::select! {
                _ = shutdown.changed() => (),
                _ = session.run(socket) => (),
            }
        })
}

struct Session {
    route: Router,
    path: String,
    headers: HeaderMap,
    peer: Option<Peer>,
    fixture: Option<AudioFixturePort>,
}

fn payload(mut v: Value) -> Option<Value> {
    if v["type"] != "response.create" {
        return None;
    }
    for field in ["response", "body", "payload"] {
        if v[field].is_object() {
            v = v[field].take();
            break;
        }
    }
    let obj = v.as_object_mut()?;
    obj.remove("type");
    obj.insert("stream".into(), Value::Bool(true));
    Some(v)
}
async fn send(out: &mut Sender, v: Value) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(30),
        out.send(Message::Text(v.to_string().into())),
    )
    .await??;
    Ok(())
}
async fn problem(out: &mut Sender, status: u16, message: &str) -> Result<()> {
    send(out,json!({"type":"error","status":status,"error":{"message":message,"type":if status<500{"invalid_request_error"}else{"server_error"}}})).await
}
impl Session {
    async fn run(self, socket: WebSocket) -> Result<()> {
        let (mut out, mut input) = socket.split();
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(300), input.next()).await?;
            let Some(msg) = msg else { break };
            let raw = match msg? {
                Message::Text(v) => v,
                Message::Close(_) => break,
                Message::Ping(_) | Message::Pong(_) => continue,
                _ => {
                    problem(&mut out, 400, "Expected a JSON text frame").await?;
                    continue;
                }
            };
            let Some(v) = serde_json::from_str(&raw).ok().and_then(payload) else {
                problem(&mut out, 400, "Expected response.create").await?;
                continue;
            };
            // Only one outstanding turn per socket. Drop the upstream body on disconnect.
            let result = {
                let turn = self.turn(v, &mut out);
                tokio::pin!(turn);
                loop {
                    tokio::select! {
                        biased;
                        done=&mut turn=>break Some(done),
                        next=input.next()=>match next {
                            Some(Ok(Message::Ping(_) | Message::Pong(_)))=>continue,
                            Some(Ok(Message::Text(s))) if serde_json::from_str::<Value>(&s).is_ok_and(|v|v["type"]=="response.cancel")=>break None,
                            _=>return Ok(()),
                        }
                    }
                }
            };
            match result {
                None => send(&mut out, json!({"type":"response.cancelled"})).await?,
                Some(Err(_)) => problem(&mut out, 502, "Responses stream interrupted").await?,
                Some(Ok(())) => (),
            }
        }
        Ok(())
    }
    async fn turn(&self, v: Value, out: &mut Sender) -> Result<()> {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(&self.path)
            .body(Body::from(serde_json::to_vec(&v)?))?;
        *req.headers_mut() = self.headers.clone();
        if let Some(peer) = self.peer {
            req.extensions_mut().insert(peer);
        }
        if let Some(port) = self.fixture {
            req.extensions_mut().insert(port);
        }
        let res = self.route.clone().oneshot(req).await?;
        let status = res.status();
        if !status.is_success() {
            return problem(
                out,
                status.as_u16(),
                status.canonical_reason().unwrap_or("Request failed"),
            )
            .await;
        }
        if !res
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"))
        {
            let result: Value = serde_json::from_slice(&to_bytes(res.into_body(), MAX).await?)?;
            ensure!(result.is_object() && !result["id"].is_null() && result["error"].is_null());
            return send(out, json!({"type":"response.completed","response":result})).await;
        }
        let mut parser = events::Events::default();
        let mut body = res.into_body().into_data_stream();
        while let Some(chunk) = body.next().await {
            for (event, raw) in parser.push(&chunk?)? {
                if raw == "[DONE]" {
                    anyhow::bail!("Missing Responses terminal event")
                }
                let mut msg: Value = serde_json::from_str(&raw)?;
                ensure!(msg.is_object());
                if msg.get("type").is_none() && event != "message" {
                    msg["type"] = json!(event);
                }
                let kind = msg["type"].as_str().unwrap_or_default();
                ensure!(!kind.is_empty());
                let terminal = matches!(
                    kind,
                    "response.completed"
                        | "response.done"
                        | "response.failed"
                        | "response.incomplete"
                        | "response.cancelled"
                        | "error"
                );
                send(out, msg).await?;
                if terminal {
                    return Ok(());
                }
            }
        }
        anyhow::bail!("Missing Responses terminal event")
    }
}
