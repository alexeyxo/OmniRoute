//! Per-route browser contracts. Ordinary verbs are registered by their owning modules.
use super::*;
use axum::http::HeaderMap;
use serde::Deserialize;
use std::sync::LazyLock;
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Standard,
    Ok,
    Decision,
    Callback,
    Ws,
    Post,
    Get,
    Job,
    Both,
}
static ROUTES: LazyLock<BTreeMap<String, Kind>> = LazyLock::new(|| {
    let entries: BTreeMap<String, Kind> =
        serde_json::from_str(include_str!("../../assets/preflights.json")).expect("CORS contracts");
    entries
        .into_iter()
        .flat_map(|(p, k)| {
            let path = p.replace('[', "{").replace(']', "}");
            let alias = (path.starts_with("/api/v1/fal/")
                || matches!(path.as_str(), "/api/v1/ws" | "/api/v1/session-leases"))
            .then(|| (path[4..].to_owned(), k));
            std::iter::once((path, k)).chain(alias)
        })
        .collect()
});
pub(super) fn routes() -> Router<App> {
    let mut router = Router::new();
    for (path, &kind) in ROUTES.iter() {
        router = router.route(
            path,
            axum::routing::options(move |h: HeaderMap| async move { respond(kind, h) }),
        )
    }
    router
}
pub(super) fn browser(path: &str, headers: &HeaderMap) -> Response {
    const STANDARD: &str = "Content-Type, Authorization, x-api-key, anthropic-version, x-omniroute-connection, X-OmniRoute-Lease-Owner, X-OmniRoute-Lease-Generation, x-internal-test, accept";
    let mut response = (StatusCode::NO_CONTENT, CORS, ()).into_response();
    let h = response.headers_mut();
    let requested = headers
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or(HeaderValue::from_static(STANDARD));
    h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, requested);
    let client = path.strip_prefix("/api").unwrap_or(path);
    if (matches!(client, "/v1" | "/v1beta" | "/a2a")
        || client.starts_with("/v1/")
        || client.starts_with("/v1beta/"))
        && let Some(origin) = headers.get(header::ORIGIN)
    {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
        h.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("x-omniroute-modality-bridge, x-omniroute-video-drilldown"),
        );
    }
    response
}
pub(super) fn matches(template: &str) -> bool {
    ROUTES.contains_key(template)
}
pub(super) const CALLBACK: &str = "/api/providers/command-code/auth/callback";
pub(super) fn allowed(origin: &HeaderValue) -> bool {
    matches!(
        origin.as_bytes(),
        b"https://commandcode.ai" | b"https://staging.commandcode.ai"
    ) || origin == "http://localhost:3000" && env::var("NODE_ENV").as_deref() == Ok("development")
}
pub(super) fn callback_headers(h: HeaderMap) -> HeaderMap {
    respond(Kind::Callback, h).headers().clone()
}
fn respond(kind: Kind, h: HeaderMap) -> Response {
    let methods = match kind {
        Kind::Standard => return (StatusCode::NO_CONTENT, CORS, ()).into_response(),
        Kind::Decision => {
            const ALLOW: &str = concat!(
                "Content-Type, Authorization, x-api-key, anthropic-version, x-omniroute-connection, ",
                "x-omniroute-allow-cross-version-fallback, x-internal-test, accept"
            );
            return (
                [
                    (header::ACCESS_CONTROL_ALLOW_METHODS, CORS[0].1),
                    (header::ACCESS_CONTROL_ALLOW_HEADERS, ALLOW),
                ],
                (),
            )
                .into_response();
        }
        Kind::Ok => return (CORS, ()).into_response(),
        Kind::Callback => {
            let requested = h
                .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or(HeaderValue::from_static("content-type"));
            let mut response = (
                StatusCode::NO_CONTENT,
                [
                    ("access-control-allow-methods", "POST, OPTIONS"),
                    ("access-control-allow-private-network", "true"),
                    ("content-type", "application/json"),
                    ("cache-control", "no-store"),
                    ("vary", "Origin, Access-Control-Request-Headers"),
                ],
                (),
            )
                .into_response();
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_HEADERS, requested);
            if let Some(origin) = h.get(header::ORIGIN).filter(|s| allowed(s)) {
                response
                    .headers_mut()
                    .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
            }
            return response;
        }
        Kind::Job => "GET, POST, DELETE, OPTIONS",
        Kind::Post => "POST, OPTIONS",
        Kind::Get | Kind::Ws => "GET, OPTIONS",
        Kind::Both => "GET, POST, OPTIONS",
    };
    let mut r = (
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, methods),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, "*"),
        ],
        (),
    )
        .into_response();
    if matches!(kind, Kind::Ws) {
        r.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    r
}
