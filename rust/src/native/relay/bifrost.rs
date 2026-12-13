use super::*;
use futures_util::StreamExt;

pub(super) struct Config {
    base: Option<String>,
    enabled: bool,
    direct: bool,
    backend: String,
    pub ms: u64,
}
impl Config {
    pub fn new(direct: bool) -> Self {
        let base = var("BIFROST_BASE_URL").map(|v| v.trim_end_matches('/').to_owned());
        let enabled = var("BIFROST_ENABLED").as_deref() != Some("0");
        let backend = var("OMNIROUTE_RELAY_BACKEND")
            .or_else(|| var("RELAY_ROUTING_BACKEND"))
            .filter(|s| matches!(s.as_str(), "ts" | "auto" | "bifrost"))
            .unwrap_or_else(|| "auto".into());
        let ms = var("BIFROST_TIMEOUT_MS")
            .and_then(|s| s.parse().ok())
            .filter(|v| *v > 0)
            .unwrap_or(30000);
        Self {
            base,
            enabled,
            direct,
            backend,
            ms,
        }
    }
    pub fn unavailable(&self) -> Option<Response> {
        if !self.enabled {
            return Some(with(
                fallback(
                    503,
                    "Bifrost sidecar disabled via BIFROST_ENABLED=0. Use /api/v1/relay/chat/completions for the TS path.",
                ),
                "x-bifrost-killswitch",
                "BIFROST_ENABLED=0",
            ));
        }
        self.base.is_none().then(||fallback(503,"Bifrost sidecar not configured. Set BIFROST_BASE_URL or use /api/v1/relay/chat/completions for the TS path."))
    }
    pub fn auto(&self) -> bool {
        !self.direct && self.backend == "auto" && self.enabled && self.base.is_some()
    }
    pub fn skip(&self, model: &str, refused: bool, app: &App) -> Option<String> {
        if self.direct {
            return None;
        }
        if !self.enabled || self.base.is_none() || self.backend == "ts" {
            return Some("bifrost".into());
        }
        if self.auto() {
            match manifest::eligibility(model) {
                None => return Some("bifrost-provider-unknown".into()),
                Some(false) => return Some("bifrost-ineligible".into()),
                Some(true) => {}
            }
            if let Some(remaining) = app
                .server
                .as_ref()
                .unwrap()
                .relay
                .cooldown
                .lock()
                .unwrap()
                .and_then(|until| until.checked_duration_since(Instant::now()))
            {
                return Some(format!(
                    "bifrost-cooldown; remaining={}",
                    remaining.as_millis()
                ));
            }
        }
        refused.then(|| "bifrost".into())
    }
    pub fn cool(&self, app: &App) {
        let ms = var("OMNIROUTE_BIFROST_FAILURE_COOLDOWN_MS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(5000);
        *app.server.as_ref().unwrap().relay.cooldown.lock().unwrap() =
            Instant::now().checked_add(Duration::from_millis(ms));
    }
    pub async fn send(&self, usage: &Usage, body: &Value) -> reqwest::Result<reqwest::Response> {
        let port = usage.app.server.as_ref().unwrap().port;
        let manifest = var("OMNIROUTE_PROVIDER_MANIFEST_URL")
            .unwrap_or_else(|| format!("http://127.0.0.1:{port}{MANIFEST}"));
        let mut upstream = usage
            .app
            .client
            .post(format!(
                "{}/v1/chat/completions",
                self.base.as_deref().unwrap()
            ))
            .timeout(Duration::from_millis(self.ms))
            .header("x-relay-token-id", &usage.id)
            .header("x-relay-client-ip", &usage.ip)
            .header("x-omniroute-provider-manifest-url", manifest)
            .json(body);
        if let Some(key) = var("BIFROST_API_KEY").or_else(|| var("OMNIROUTE_BIFROST_KEY")) {
            upstream = upstream.bearer_auth(key);
        }
        if let Some(id) = &usage.request_id {
            upstream = upstream.header("x-request-id", id);
        }
        upstream.send().await
    }
    pub async fn respond(
        self,
        upstream: reqwest::Response,
        usage: Usage,
        prefix: &str,
        stream: bool,
    ) -> Response {
        if !self.direct {
            *usage
                .app
                .server
                .as_ref()
                .unwrap()
                .relay
                .cooldown
                .lock()
                .unwrap() = None;
        }
        let status = upstream.status();
        let mut headers = HeaderMap::new();
        for (name, value) in upstream.headers() {
            if matches!(
                name.as_str(),
                "content-type"
                    | "retry-after"
                    | "x-request-id"
                    | "cache-control"
                    | "content-encoding"
                    | "x-accel-buffering"
            ) || name.as_str().starts_with("x-ratelimit-")
            {
                headers.insert(name.clone(), value.clone());
            }
        }
        headers
            .entry(header::CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("application/json"));
        headers.insert("x-routed-by", HeaderValue::from_static("bifrost"));
        if !self.direct {
            headers.insert("x-routing-backend", HeaderValue::from_static("bifrost"));
        }
        if let Ok(v) = prefix.parse() {
            headers.insert("x-relay-token", v);
        }
        let code = status.as_u16();
        if !status.is_success() {
            let mut bytes = Vec::new();
            let mut chunks = upstream.bytes_stream();
            while let Some(Ok(chunk)) = chunks.next().await {
                if bytes.len() + chunk.len() > 65536 {
                    break;
                }
                bytes.extend_from_slice(&chunk);
            }
            usage.finish(code, true).await;
            headers.remove(header::CONTENT_ENCODING);
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            return (status, headers, Json(normalize(status, &bytes))).into_response();
        }
        let body = if stream && var("BIFROST_STREAMING_ENABLED").as_deref() != Some("0") {
            let mut pending = Pending(Some(usage));
            let mut chunks = upstream.bytes_stream();
            Body::from_stream(async_stream::stream! {
                while let Some(chunk) = chunks.next().await {
                    match chunk {
                        Ok(data) => yield Ok(data),
                        Err(err) => {
                            let usage = pending.0.take().unwrap();
                            if self.auto() {
                                self.cool(&usage.app);
                            }
                            usage.finish(if err.is_timeout() { 504 } else { code }, true).await;
                            yield Err(err);
                            return;
                        }
                    }
                }
                pending.0.take().unwrap().finish(code, false).await;
            })
        } else {
            usage.finish(code, false).await;
            Body::from_stream(upstream.bytes_stream())
        };
        (status, headers, body).into_response()
    }
}

// A client can disconnect before the next poll, even before the first SSE frame.
struct Pending(Option<Usage>);
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(usage) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(usage.finish(499, true));
        }
    }
}
fn normalize(status: StatusCode, bytes: &[u8]) -> Value {
    let parsed: Value = serde_json::from_slice(bytes).unwrap_or_default();
    let message = parsed["error"]["message"]
        .as_str()
        .or_else(|| parsed["message"].as_str())
        .or_else(|| std::str::from_utf8(bytes).ok())
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 512
                && !s.contains(['<', '>', '\n', '\r', '/', '\\', '{'])
                && !["bearer ", "sk-", "api_key", "relay_"]
                    .iter()
                    .any(|word| s.to_ascii_lowercase().contains(word))
        })
        .unwrap_or_else(|| {
            status
                .canonical_reason()
                .unwrap_or("Upstream request failed")
        });
    let mut result = error_body(status.as_u16(), message);
    if parsed["error"]["message"] == message {
        result["upstream_details"] = json!({"error":{"message":message}});
    } else if parsed.is_null() && std::str::from_utf8(bytes).is_ok_and(|v| v == message) {
        result["upstream_details"] = json!({"_rawText":message});
    }
    result
}
