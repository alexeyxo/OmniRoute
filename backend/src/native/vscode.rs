//! VS Code's grouped and provider-native entry points share gateway admission.
mod catalog;
mod sanitize;
use super::*;
use axum::body::{Body, to_bytes};
use std::sync::LazyLock;

const ROOT: &str = "/api/v1/vscode/";
pub(super) fn matches(template: &str) -> bool {
    template.starts_with(ROOT) || template == "/api/v1/combos"
}
pub(super) fn routes() -> Router<App> {
    let mut r = Router::new().route("/api/v1/combos", get(catalog::combos).options(options));
    for root in ["/api/v1/vscode/{token}", "/api/v1/vscode/raw/{token}"] {
        for suffix in ["", "/models", "/v1/models", "/api/tags"] {
            r = r.route(
                &format!("{root}{suffix}"),
                get(catalog::list).options(options),
            );
        }
        r = r
            .route(
                &format!("{root}/combos"),
                get(catalog::combos).options(options),
            )
            .route(
                &format!("{root}/api/version"),
                get(|| async { (CORS, Json(json!({"version":"0.6.4"}))) }).options(options),
            )
            .route(
                &format!("{root}/api/show"),
                post(catalog::list).options(options),
            );
        for suffix in [
            "/chat/completions",
            "/v1/chat/completions",
            "/api/chat",
            "/responses",
        ] {
            r = r.route(&format!("{root}{suffix}"), post(send).options(options));
        }
    }
    for path in [
        "/api/v1/vscode/combos/{token}",
        "/api/v1/vscode/combos/{token}/{*slug}",
    ] {
        r = r.route(
            path,
            get(catalog::list)
                .post(catalog::list)
                .options(|| async { (CORS, ()) }),
        );
    }
    r
}
fn parts(path: &str) -> Option<(&str, &str)> {
    let part = path.strip_prefix(ROOT)?;
    let pair = part
        .strip_prefix("raw/")
        .or_else(|| part.strip_prefix("combos/"))
        .unwrap_or(part);
    Some(pair.split_once('/').unwrap_or((pair, "")))
}
pub(super) fn authenticate(req: &mut Request) -> Result<(), Box<Response>> {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::POST)
        && let Some((key, _)) = parts(req.uri().path())
        && !req.headers().contains_key(header::AUTHORIZATION)
        && !req.headers().contains_key("x-api-key")
    {
        let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
            .map_err(|_| Box::new(error(StatusCode::UNAUTHORIZED, "Invalid API key")))?;
        value.set_sensitive(true);
        req.headers_mut().insert(header::AUTHORIZATION, value);
    }
    Ok(())
}
pub(super) fn endpoint(path: &str) -> &str {
    if path.starts_with("/api/v1/vscode/combos/") {
        return "/v1/combos";
    }
    match parts(path).map(|(_, p)| p) {
        Some("api/chat" | "chat/completions" | "v1/chat/completions") => "/v1/chat/completions",
        Some("responses") => "/v1/responses",
        Some("combos") => "/v1/combos",
        Some(_) => "/v1/models",
        None => path,
    }
}
async fn options(req: Request) -> Response {
    let suffix = parts(req.uri().path()).map_or("models", |(_, p)| p);
    match suffix {
        "models" | "v1/models" | "responses" | "api/chat" => {
            let methods = if suffix.ends_with("models") {
                "GET, OPTIONS"
            } else {
                "GET, POST, OPTIONS"
            };
            (
                [
                    (header::ACCESS_CONTROL_ALLOW_METHODS, methods),
                    (header::ACCESS_CONTROL_ALLOW_HEADERS, "*"),
                ],
                (),
            )
                .into_response()
        }
        "" | "combos" => (CORS, ()).into_response(),
        _ => (StatusCode::NO_CONTENT, CORS, ()).into_response(),
    }
}
fn resolve(body: &mut Value) {
    static FAMILY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^((?:gpt-|claude)[a-z0-9._-]+)__provider_([a-z0-9-]+)$").unwrap()
    });
    let Some(id) = body["model"].as_str() else {
        return;
    };
    let (base, tier) = id
        .rsplit_once("__tier_")
        .filter(|(_, t)| matches!(*t, "priority" | "flex"))
        .map_or((id, None), |(b, t)| (b, Some(t.to_owned())));
    body["model"] = FAMILY.replace(base, "$2/$1").into_owned().into();
    if let Some(t) = tier
        && body["service_tier"].is_null()
    {
        body["service_tier"] = t.into()
    }
}
async fn send(State(app): State<App>, req: Request) -> Response {
    let (mut head, body) = req.into_parts();
    let Ok(bytes) = to_bytes(body, 32 * 1024 * 1024).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Ok(mut v) = serde_json::from_slice::<Value>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "Invalid JSON");
    };
    if std::env::var("OMNIROUTE_VSCODE_SANITIZE_CONTEXT").as_deref() != Ok("0") {
        sanitize::clean(&mut v);
    }
    resolve(&mut v);
    if head.uri.path().starts_with("/api/v1/vscode/raw/")
        && let Some((base, effort)) = v["model"].as_str().and_then(|id| id.rsplit_once('-'))
        && matches!(effort, "low" | "medium" | "high" | "xhigh")
        && let Ok(snapshot) = app.current().await
    {
        let models = visible_models(&snapshot, head.extensions.get::<keys::Policy>());
        if models.iter().any(|m| m["id"] == base) && !models.iter().any(|m| m["id"] == v["model"]) {
            let (base, effort) = (json!(base), json!(effort));
            v["model"] = base;
            if v["reasoning_effort"].is_null() && v["reasoning"]["effort"].is_null() {
                v["reasoning_effort"] = effort
            }
        }
    }
    // The tokenized TypeScript route converts only SSE to Ollama NDJSON.
    let ollama = head.uri.path().ends_with("/api/chat") && v["stream"] != false;
    head.uri = if ollama {
        "/api/chat"
    } else {
        endpoint(head.uri.path())
    }
    .parse()
    .expect("canonical URI");
    head.headers.remove(header::CONTENT_LENGTH);
    let request = Request::from_parts(head, Body::from(v.to_string()));
    if ollama {
        compat::chat(State(app), request).await
    } else {
        proxy::forward(State(app), request).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn service_tier_and_provider() {
        let mut v = json!({"model":"gpt-5.5__provider_cx__tier_flex"});
        resolve(&mut v);
        assert_eq!(v, json!({"model":"cx/gpt-5.5","service_tier":"flex"}));
    }
}
