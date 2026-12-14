//! Authenticated relay routes share accounting, model grants and request guards.
mod bifrost;
pub(super) mod guard;
mod manifest;
mod usage;
use super::*;
use axum::{
    body::{Body, Bytes},
    http::HeaderMap,
};
use routing::timestamp;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Mutex, time::Instant};
use usage::Usage;

const ROOT: &str = "/api/v1/relay/chat/completions";
const DIRECT: &str = "/api/v1/relay/chat/completions/bifrost";
const MANIFEST: &str = "/api/v1/provider-plugin-manifest";

pub(crate) fn matches(path: &str) -> bool {
    matches!(path, ROOT | DIRECT | MANIFEST)
}
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route(ROOT, post(handle).options(options))
        .route(DIRECT, post(handle).options(options))
        .route(MANIFEST, get(manifest::get).options(manifest::options))
}

#[derive(Default)]
pub(crate) struct Runtime {
    ips: Mutex<HashMap<(String, String), (u64, u64)>>,
    cooldown: Mutex<Option<Instant>>,
}

impl Runtime {
    fn limited(&self, id: &str, ip: &str, minute: u64) -> bool {
        let limit = var("RELAY_IP_PER_MINUTE").map_or(30, |s| s.parse::<u64>().unwrap_or(0));
        if limit == 0 {
            return false;
        }
        let mut buckets = self.ips.lock().unwrap();
        if buckets.len() > 10000 {
            buckets.retain(|_, (start, _)| *start >= minute);
        }
        let entry = buckets.entry((id.to_owned(), ip.to_owned())).or_default();
        if entry.0 != minute {
            *entry = (minute, 0);
        }
        if entry.1 >= limit {
            return true;
        }
        entry.1 += 1;
        false
    }
}
fn var(key: &str) -> Option<String> {
    env::var(key).ok().filter(|s| !s.is_empty())
}
fn text<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}
fn with(mut r: Response, key: &'static str, value: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(value) {
        r.headers_mut().insert(key, v);
    }
    r
}
fn cors(mut r: Response) -> Response {
    for (k, v) in CORS {
        r.headers_mut().insert(k, HeaderValue::from_static(v));
    }
    r
}
async fn options() -> Response {
    cors(StatusCode::NO_CONTENT.into_response())
}

pub(super) fn error_body(status: u16, message: &str) -> Value {
    let (kind, code) = match status {
        400 => ("invalid_request_error", "bad_request"),
        401 => ("authentication_error", "invalid_api_key"),
        402 => ("billing_error", "payment_required"),
        403 => ("permission_error", "permission_denied"),
        404 => ("invalid_request_error", "model_not_found"),
        429 => ("rate_limit_error", "rate_limit_exceeded"),
        502 => ("server_error", "bad_gateway"),
        503 => ("server_error", "service_unavailable"),
        504 => ("server_error", "gateway_timeout"),
        499 => ("client_disconnected", "client_disconnected"),
        500.. => ("server_error", "internal_server_error"),
        _ => ("invalid_request_error", ""),
    };
    json!({"error":{"message":message,"type":kind,"code":code}})
}
fn fault(status: u16, message: &str) -> Response {
    cors(
        (
            StatusCode::from_u16(status).unwrap(),
            Json(error_body(status, message)),
        )
            .into_response(),
    )
}
fn fallback(status: u16, message: &str) -> Response {
    with(fault(status, message), "x-bifrost-fallback", ROOT)
}
fn fail(_: anyhow::Error) -> Response {
    fault(500, "Internal server error")
}

async fn handle(State(app): State<App>, req: Request) -> Response {
    let direct = req.uri().path() == DIRECT;
    let config = bifrost::Config::new(direct);
    if direct && let Some(r) = config.unavailable() {
        return r;
    }
    let headers = req.headers();
    let secret = text(headers, "authorization")
        .split_once(char::is_whitespace)
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, v)| v.trim())
        .unwrap_or_else(|| text(headers, "x-relay-token"));
    if secret.is_empty() {
        return fault(401, "Missing relay token");
    }
    let hash = hex::encode(Sha256::digest(secret.as_bytes()));
    let start = Instant::now();
    let token = match app.store.run(move |db| usage::lookup(db, &hash)).await {
        Ok(Ok(token)) => token,
        Ok(Err(r)) => return *r,
        Err(e) => return fail(e),
    };
    let refused = token.guard && guard::agent(headers, token.strict);
    if direct && refused {
        return fallback(
            503,
            "This request is served by the TS path. Use /api/v1/relay/chat/completions.",
        );
    }
    let ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|peer| peer.0.ip().to_canonical().to_string())
        .unwrap_or_else(|| "unknown".into());
    let agent = text(headers, "user-agent");
    let usage = Usage {
        app: app.clone(),
        id: token.id,
        grant: token.grant,
        ip,
        start,
        request_id: headers
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        agent: if agent.is_empty() {
            "unknown".into()
        } else {
            agent.chars().take(256).collect()
        },
    };
    let Ok(raw) = axum::body::to_bytes(req.into_body(), 32 * 1024 * 1024).await else {
        return fault(413, "Request body too large");
    };
    let body = serde_json::from_slice::<Value>(&raw).unwrap_or_default();
    let model = body["model"].as_str().unwrap_or_default();
    let invalid = if body.is_null() {
        Some("Invalid JSON body".to_owned())
    } else if direct {
        guard::validate(&body)
    } else {
        None
    };
    let blocked = if token.injection && invalid.is_none() {
        guard::detections(&body)
    } else {
        None
    };
    let allowed = token.models.is_empty()
        || token
            .models
            .iter()
            .any(|s| s == model || s.strip_suffix('*').is_some_and(|p| model.starts_with(p)));
    let charge = invalid.is_none() && (blocked.is_some() || allowed);
    let usage = match usage.reserve(charge).await {
        Ok(Ok(usage)) => usage,
        Ok(Err(r)) => return *r,
        Err(e) => return fail(e),
    };
    if let Some(message) = invalid {
        return fault(400, &message);
    }
    if let Some(n) = blocked {
        usage.finish(400, true).await;
        let mut error = error_body(400, "Request blocked: potential prompt injection detected");
        error["detections"] = json!(n);
        return cors((StatusCode::BAD_REQUEST, Json(error)).into_response());
    }
    if !allowed {
        let model =
            if model.len() <= 256 && !model.contains(['\n', '\r', '\\']) && !model.starts_with('/')
            {
                model
            } else {
                "[redacted]"
            };
        return fault(
            403,
            &format!("Model \"{model}\" not allowed by this relay token"),
        );
    }
    let prefix = format!("{}...", token.prefix);
    let mut reason = config.skip(model, refused, &app);
    if reason.is_none() {
        match config.send(&usage, &body).await {
            Ok(upstream) => {
                return config
                    .respond(upstream, usage, &prefix, body["stream"] == true)
                    .await;
            }
            Err(e) if config.auto() => {
                config.cool(&app);
                reason = Some("bifrost-error".into());
                drop(e);
            }
            Err(e) => {
                let status = if direct && e.is_timeout() { 504 } else { 502 };
                let message = if e.is_timeout() {
                    format!("Bifrost sidecar timed out after {}ms", config.ms)
                } else {
                    "Bifrost sidecar unreachable: fetch failed".into()
                };
                usage.finish(status, true).await;
                return fallback(status, &message);
            }
        }
    }
    if refused && matches!(model.split('/').next(), Some("claude" | "cc" | "anthropic")) {
        usage.finish(403, true).await;
        return fault(403, "Client agent not allowed for this provider");
    }
    let mut response = local(&usage, raw).await;
    let code = response.status().as_u16();
    usage.finish(code, code >= 500).await;
    response = with(
        with(response, "x-relay-token", &prefix),
        "x-routing-backend",
        "ts",
    );
    if config.auto()
        && let Some(reason) = reason
    {
        response = with(response, "x-routing-fallback", &reason);
        if reason != "bifrost" {
            response = with(
                response,
                "x-routing-fallback-reason",
                reason.split(';').next().unwrap(),
            );
        }
    }
    response
}

// Use the same native inference path, with a fresh request. No relay secret,
// dashboard cookies or caller-supplied connection overrides reach the provider.
pub(crate) struct Principal(pub String);
async fn local(usage: &Usage, body: Bytes) -> Response {
    let mut req = Request::post("/v1/chat/completions")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    req.extensions_mut()
        .insert(Arc::new(Principal(format!("relay:{}", usage.id))));
    if let Some(id) = usage.request_id.as_ref().and_then(|s| s.parse().ok()) {
        req.headers_mut().insert("x-request-id", id);
    }
    proxy::forward(State(usage.app.clone()), req).await
}
