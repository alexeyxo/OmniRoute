//! Dashboard events never include prompts, responses, headers or credentials.
use super::*;
use axum::{
    extract::{
        Query,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
};
use std::time::Instant;
use tokio::sync::broadcast;

pub(crate) struct Bus(broadcast::Sender<Arc<Value>>);
impl Default for Bus {
    fn default() -> Self {
        Self(broadcast::channel(256).0)
    }
}
pub(super) fn enabled() -> bool {
    env::var("OMNIROUTE_ENABLE_LIVE_WS")
        .map_or(true, |s| s == "1" || s.eq_ignore_ascii_case("true"))
}
pub(crate) struct Attempt<'a> {
    bus: &'a Bus,
    data: Value,
    start: Instant,
    done: bool,
}
impl Bus {
    fn emit(&self, channel: &str, event: &str, data: &Value) {
        let _=self.0.send(Arc::new(json!({"type":"event","event":event,"channel":channel,"data":data,"timestamp":chrono::Utc::now().timestamp_millis()})));
    }
    pub(crate) fn begin(
        &self,
        provider: &str,
        model: &str,
        index: usize,
        combo: Option<String>,
    ) -> Option<Attempt<'_>> {
        if self.0.receiver_count() == 0 {
            return None;
        }
        let data = json!({"id":uuid::Uuid::new_v4().to_string(),"provider":provider,"model":model,"targetIndex":index,"comboName":combo,"timestamp":chrono::Utc::now().timestamp_millis()});
        self.emit("requests", "request.started", &data);
        if combo.is_some() {
            self.emit("combo", "combo.target.attempt", &data)
        }
        Some(Attempt {
            bus: self,
            data,
            start: Instant::now(),
            done: false,
        })
    }
}
impl Attempt<'_> {
    pub(crate) fn finish(mut self, status: StatusCode) {
        self.data["statusCode"] = json!(status.as_u16());
        self.end(status.is_success());
    }
    fn end(&mut self, success: bool) {
        self.done = true;
        self.data["status"] = json!(if success { "success" } else { "error" });
        self.data["latencyMs"] = json!(self.start.elapsed().as_millis());
        self.bus.emit(
            "requests",
            if success {
                "request.completed"
            } else {
                "request.failed"
            },
            &self.data,
        );
        if !self.data["comboName"].is_null() {
            self.bus.emit(
                "combo",
                if success {
                    "combo.target.succeeded"
                } else {
                    "combo.target.failed"
                },
                &self.data,
            )
        }
    }
}
impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.end(false)
        }
    }
}

async fn permitted(app: &App, h: &HeaderMap, ip: Option<std::net::IpAddr>) -> bool {
    auth::valid(app, h)
        || matches!(
            management::authorize(app.clone(), h, "/live-ws".to_owned(), ip, false).await,
            Ok(None)
        )
}
pub(super) async fn upgrade(
    State(app): State<App>,
    Query(q): Query<BTreeMap<String, String>>,
    ws: WebSocketUpgrade,
    req: Request,
) -> Response {
    if !enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|peer| peer.0.ip().to_canonical());
    let mut h = req.into_parts().0.headers;
    if !h.contains_key(header::AUTHORIZATION)
        && let Some(token) = q.get("token").filter(|s| !s.is_empty())
        && let Ok(v) = HeaderValue::from_str(&format!("Bearer {token}"))
    {
        h.insert(header::AUTHORIZATION, v);
    }
    if !permitted(&app, &h, ip).await {
        return management::denied(StatusCode::UNAUTHORIZED, "Authentication required");
    }
    ws.max_frame_size(16384)
        .max_message_size(16384)
        .on_upgrade(move |socket| serve(socket, app, h, ip))
}
async fn send(ws: &mut WebSocket, v: &Value) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_secs(5),
            ws.send(Message::Text(v.to_string().into()))
        )
        .await,
        Ok(Ok(()))
    )
}
async fn serve(mut ws: WebSocket, app: App, h: HeaderMap, ip: Option<std::net::IpAddr>) {
    let server = app.server.as_ref().unwrap();
    let mut events = server.live.0.subscribe();
    let mut shutdown = server.shutdown.subscribe();
    let mut subscriptions = Vec::new();
    let mut recheck = tokio::time::interval(Duration::from_secs(30));
    let mut last = Instant::now();
    if !send(&mut ws, &json!({"type":"welcome","data":[]})).await {
        return;
    }
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = recheck.tick() => {
                if last.elapsed()>Duration::from_secs(75) || !permitted(&app,&h,ip).await { break }
            }
            msg = ws.recv() => {
                let Some(Ok(msg))=msg else{break};
                last=Instant::now();
                match msg{
                    Message::Text(text)=>{
                        let Ok(data)=serde_json::from_str::<Value>(&text) else{break};
                        if data["type"]=="subscribe"{
                            subscriptions=["requests","combo","credentials"].into_iter()
                               .filter(|c|data["channels"].as_array().is_some_and(|a|a.iter().any(|v|v==c))).collect();
                        }else if data["type"]=="ping"&&!send(&mut ws,&json!({"type":"pong"})).await{break}
                    }
                    Message::Close(_)=>break,
                    _=>()
                }
            }
            next = events.recv()=>match next{
                Ok(v)=>if subscriptions.iter().any(|s|v["channel"]==*s)&&!send(&mut ws,&v).await{break},
                Err(broadcast::error::RecvError::Lagged(_))=>continue,
                Err(_)=>break
            }
        }
    }
    let _ = ws.send(Message::Close(None)).await;
}
