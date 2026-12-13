use super::*;
use axum::response::sse::{Event, Sse};
use std::{collections::VecDeque, convert::Infallible};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::broadcast,
};
#[derive(Default)]
struct Ring {
    lines: VecDeque<Value>,
    bytes: usize,
}
pub(super) struct Logs {
    buffer: Mutex<Ring>,
    events: broadcast::Sender<Value>,
}
impl Default for Logs {
    fn default() -> Self {
        Self {
            buffer: Default::default(),
            events: broadcast::channel(128).0,
        }
    }
}
impl Logs {
    async fn add(&self, stream: &str, line: &[u8], secret: &str) {
        let text = String::from_utf8_lossy(line);
        let lower = text.to_ascii_lowercase();
        let text = if [
            "authorization:",
            "api_key",
            "api-key",
            "access_token",
            "password=",
            "bearer ",
        ]
        .iter()
        .any(|s| lower.contains(s))
        {
            "[redacted]".to_owned()
        } else if secret.is_empty() {
            text.into_owned()
        } else {
            text.replace(secret, "[redacted]")
        };
        let mut ring = self.buffer.lock().await;
        let event = json!({"ts":chrono::Utc::now().timestamp_millis(),"stream":stream,"line":text});
        ring.bytes += text.len() + 64;
        ring.lines.push_back(event.clone());
        while ring.bytes > 5 * 1024 * 1024 {
            if let Some(old) = ring.lines.pop_front() {
                ring.bytes -= old["line"].as_str().unwrap_or_default().len() + 64;
            }
        }
        let _ = self.events.send(event);
    }
    pub fn watch(
        self: &Arc<Self>,
        mut pipe: impl AsyncRead + Unpin + Send + 'static,
        stream: &'static str,
        secret: &str,
    ) {
        let logs = self.clone();
        let secret = secret.to_owned();
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            let mut line = Vec::new();
            while let Ok(n) = pipe.read(&mut chunk).await {
                if n == 0 {
                    if !line.is_empty() {
                        logs.add(stream, &line, &secret).await
                    }
                    break;
                }
                for &b in &chunk[..n] {
                    if b == b'\n' {
                        let raw = if line.len() > 65536 {
                            b"[oversize line omitted]".as_slice()
                        } else {
                            &line
                        };
                        logs.add(stream, raw, &secret).await;
                        line.clear();
                    } else if b != b'\r' && line.len() <= 65536 {
                        line.push(b)
                    }
                }
            }
        });
    }
    async fn subscribe(&self, query: BTreeMap<String, String>) -> Response {
        let tail = query
            .get("tail")
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|n| *n != 0)
            .unwrap_or(200)
            .min(1000);
        let filter = query
            .get("filter")
            .map(|v| v.to_lowercase())
            .unwrap_or_default();
        if filter.encode_utf16().count() > 200 {
            return service_error(StatusCode::BAD_REQUEST, "filter exceeds maximum length");
        }
        let include = move |line: &Value| {
            filter.is_empty()
                || line["line"]
                    .as_str()
                    .is_some_and(|v| v.to_lowercase().contains(&filter))
        };
        let (history, mut rx) = {
            let ring = self.buffer.lock().await;
            let mut v = ring
                .lines
                .iter()
                .rev()
                .filter(|s| include(s))
                .take(tail)
                .cloned()
                .collect::<Vec<_>>();
            v.reverse();
            (v, self.events.subscribe())
        };
        let events = async_stream::stream! {
        yield Ok::<_,Infallible>(Event::default().event("snapshot").data(json!(history).to_string()));
        let mut timer=tokio::time::interval(Duration::from_secs(15));timer.tick().await;
        loop{
        tokio::select!{
        line=rx.recv()=>match line{
        Ok(row) if include(&row)=>yield Ok(Event::default().event("log").data(row.to_string())),
        Ok(_)|Err(broadcast::error::RecvError::Lagged(_))=>continue,
        Err(_)=>break
        },
        _=timer.tick()=>yield Ok(Event::default().event("heartbeat").data("{}"))
        }
        }
        };
        (
            [
                (header::CACHE_CONTROL, "no-cache"),
                (header::CONNECTION, "keep-alive"),
                (
                    axum::http::HeaderName::from_static("x-accel-buffering"),
                    "no",
                ),
            ],
            Sse::new(events),
        )
            .into_response()
    }
}
pub(super) async fn stream(
    State(app): State<App>,
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<BTreeMap<String, String>>,
    h: axum::http::HeaderMap,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let Some(i) = SERVICES.iter().position(|s| s.id == name) else {
        return service_error(
            StatusCode::NOT_FOUND,
            &format!("Service '{name}' not found"),
        );
    };
    let logs = app.server.as_ref().unwrap().services.slots[i]
        .lock()
        .await
        .logs
        .clone();
    logs.subscribe(q).await
}
