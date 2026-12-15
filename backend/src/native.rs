mod audio;
mod cloud_agents;
mod controls;
pub(crate) mod observability;
pub(crate) mod panel;
mod preflight;
pub(crate) mod services;
mod specialty;
pub(crate) use controls::{settings::count_discovery, suites};
pub(crate) use specialty::wakeups::tick as wakeup_tick;
pub(crate) use specialty::{FalSockets, SignIns, tokens};
pub(crate) use specialty::{url as fixture_url, web};
mod discovery_results;
mod events;
mod leases;
pub(crate) mod live;
pub(crate) mod management;
pub(crate) mod relay;
pub(super) mod responses_ws;
pub(crate) mod video;
mod vscode;
use super::*;
use axum::http::{Method, header};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
pub(super) const CORS: [(&str, &str); 2] = [
    (
        "access-control-allow-methods",
        "GET, POST, PUT, DELETE, PATCH, OPTIONS",
    ),
    (
        "access-control-allow-headers",
        "Content-Type, Authorization, x-api-key, anthropic-version, x-omniroute-connection, x-omniroute-allow-cross-version-fallback, X-OmniRoute-Lease-Owner, X-OmniRoute-Lease-Generation, x-internal-test, accept",
    ),
];
type Map = BTreeMap<String, Value>;
pub fn routes() -> Router<App> {
    let mut app = Router::new()
        .merge(relay::routes())
        .route("/api/v1/session-leases", post(leases::handle))
        .route("/v1/session-leases", post(leases::handle))
        .route("/live-ws", get(live::upgrade))
        .merge(controls::routes())
        .merge(services::routes())
        .merge(preflight::routes())
        .merge(panel::routes())
        .merge(vscode::routes())
        .merge(audio::routes())
        .merge(video::routes())
        .merge(specialty::routes())
        .merge(controls::missing_routes())
        .route(
            "/api/admin/concurrency",
            get(pace::admission::handle).post(pace::admission::handle),
        )
        .route("/api/shutdown", post(lifecycle))
        .route(
            "/api/system/version",
            get(update::handle).post(update::handle),
        )
        .route("/api/restart", post(lifecycle))
        .merge(cli::routes())
        .merge(console::routes())
        .merge(compression::routes())
        .route(
            "/api/sync/cloud",
            get(cloud_sync::handle).post(cloud_sync::handle),
        )
        .merge(versions::routes())
        .merge(bridge::routes())
        .merge(billing::routes())
        .merge(price_sync::routes())
        .merge(reports::routes())
        .merge(qdrant::routes())
        .merge(providers::routes())
        .merge(quota::routes())
        .merge(keys::templates::routes())
        .merge(reasoning::routes())
        .merge(gamification::routes())
        .merge(log_export::routes())
        .merge(job_registry::routes())
        .merge(auth::security_routes())
        .merge(cloud_agents::routes())
        .merge(discovery_results::routes())
        .merge(conversations::routes())
        .merge(teams::routes())
        .merge(preferences::routes())
        .merge(provider_options::routes())
        .merge(tasks::routes())
        .merge(agents::routes())
        .merge(backup::routes())
        .merge(workbench::routes())
        .merge(compat::routes())
        .merge(registered::routes())
        .merge(radar::routes())
        .merge(presets::routes())
        .merge(jobs::routes())
        .merge(database::routes())
        .merge(operations::routes())
        .merge(egress::routes())
        .merge(search::routes())
        .merge(tools::routes())
        .merge(resilience::routes())
        .merge(oauth::routes())
        .merge(intelligence::routes())
        .merge(catalog::routes())
        .route(
            "/api/settings/openrouter-routing",
            get(openrouter::settings).put(openrouter::settings),
        )
        .merge(keys::groups::routes())
        .route(
            "/api/keys/{id}/regenerate",
            axum::routing::post(keys::secret::regenerate),
        )
        .route("/api/keys/{id}/devices", get(keys::devices::list))
        .route("/api/keys", get(keys::manage).post(keys::manage))
        .route("/api/keys/import", post(keys::manage))
        .route(
            "/api/keys/{id}",
            get(keys::manage).patch(keys::manage).delete(keys::manage),
        )
        .route("/api/keys/{id}/reveal", get(keys::manage))
        .route(
            "/api/settings/feature-flags",
            get(flags::handle).put(flags::handle).delete(flags::handle),
        )
        .route("/api/settings", get(settings).patch(settings).put(settings))
        .route(
            "/api/settings/ip-filter",
            get(ip_filter::read).put(ip_filter::update),
        )
        .route("/api/settings/favicon", get(favicon::get_icon))
        .route("/api/settings/require-login", get(settings).post(settings))
        .route("/api/models", get(catalog).put(update_alias))
        .route("/api/models/catalog", get(catalog::grouped));
    for path in [
        "/api/monitoring/health",
        "/api/storage/health",
        "/api/init",
        "/api/provider-metrics",
        "/api/audit",
    ] {
        app = app.route(path, get(info));
    }
    app
}
fn has_password(s: &Map) -> bool {
    s.get("password")
        .and_then(Value::as_str)
        .is_some_and(|v| !v.is_empty())
        || env::var("INITIAL_PASSWORD").is_ok_and(|v| !v.is_empty())
}
fn initial(s: &Map) -> bool {
    !has_password(s) && s.get("setupComplete") != Some(&Value::Bool(true))
}
pub(super) async fn direct_local(req: Request, next: axum::middleware::Next) -> Response {
    let direct = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|ip| ip.0.ip().to_canonical().is_loopback());
    if !direct
        || [
            "forwarded",
            "x-forwarded-for",
            "x-real-ip",
            "x-forwarded-host",
        ]
        .iter()
        .any(|h| req.headers().contains_key(*h))
    {
        return error(StatusCode::FORBIDDEN, "Local access required");
    }
    next.run(req).await
}
pub async fn guard(app: App, mut req: Request, next: Next) -> Response {
    let t = std::time::Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    auth::screen(&app, &mut req).await;
    if let Err(r) = vscode::authenticate(&mut req) {
        return *r;
    }
    let headers = req.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default();
    let hostname = host.split(':').next().unwrap_or_default();
    if !matches!(hostname, "localhost" | "127.0.0.1") && !host.starts_with("[::1]") {
        return error(StatusCode::FORBIDDEN, "Untrusted host");
    }
    let api = path != "/metrics"
        && path != "/api/v1/issues/report"
        && !path.starts_with("/api/v1/management/")
        && !registered::management(&path)
        && (!path.starts_with("/api/")
            || matches!(path.as_str(), "/api/v1" | "/api/chat" | "/api/tags")
            || path.starts_with("/api/v1/")
            || matches!(
                path.as_str(),
                "/api/skills/collect/chaos" | "/api/usage/om-usage"
            )
            || path.starts_with("/api/cursor-cli/")
            || path.starts_with("/api/launch/")
            || (path == "/api/a2a/tasks" && method == Method::POST)
            || jobs::matches(&path)
            || path.starts_with("/api/v1beta/"));
    let origin = headers.get(header::ORIGIN).cloned();
    let cross = origin.as_ref().is_some_and(|o| {
        o.as_bytes() != format!("http://{host}").as_bytes()
            && o.as_bytes() != format!("https://{host}").as_bytes()
    });
    // The free catalog is public. Cross-origin requests must only see the
    // public projection, even if the browser also supplies a session cookie.
    let summary =
        path == "/api/free-tier/summary" && matches!(method, Method::GET | Method::OPTIONS);
    // Browser preflights are answered by the HTTP pipeline before the route handler.
    // Cross-origin requests still go through the existing origin checks.
    let browser_preflight = method == Method::OPTIONS
        && !cross
        && origin.is_some()
        && headers.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    if summary && !browser_preflight && (cross || method == Method::OPTIONS) {
        return next.run(req).await;
    }
    // These four handlers validate the WebAuthn origin and RP themselves.
    if method == Method::POST && auth::ceremony::matches(&path) {
        return next.run(req).await;
    }
    // A single-use state issued by an authenticated administrator is required
    // by the callback. Only the same trusted origins as the preflight may POST.
    if path == preflight::CALLBACK
        && method == Method::POST
        && origin.as_ref().is_some_and(preflight::allowed)
    {
        return next.run(req).await;
    }
    let callback_preflight = method == Method::OPTIONS && path == preflight::CALLBACK;
    let cloud = cloud_agents::matches(&path);
    if cross
        && !(path == "/embed/quota" && method == Method::GET)
        && !cloud
        && !callback_preflight
        && (!api
            || !env::var("CORS_ORIGIN").is_ok_and(|allowed| {
                (allowed.starts_with("https://") || allowed.starts_with("http://"))
                    && origin
                        .as_ref()
                        .is_some_and(|o| o.as_bytes() == allowed.as_bytes())
            }))
    {
        return error(StatusCode::FORBIDDEN, "Untrusted origin");
    }
    let client = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|peer| peer.0.ip().to_canonical());
    if api
        && !app
            .server
            .as_ref()
            .unwrap()
            .filter
            .read()
            .await
            .allows(client)
    {
        return error(StatusCode::FORBIDDEN, "IP is not allowed");
    }
    let template = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str())
        .unwrap_or_default();
    if browser_preflight
        && !template.is_empty()
        && (path.starts_with("/api/")
            || path == "/a2a"
            || path.starts_with("/v1/")
            || path.starts_with("/v1beta/"))
    {
        return preflight::browser(&path, headers);
    }
    if method == Method::OPTIONS && preflight::matches(template) {
        let mut res = next.run(req).await;
        if cross
            && !callback_preflight
            && let Some(origin) = origin
        {
            res.headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            if !res.headers().contains_key(header::VARY) {
                res.headers_mut()
                    .insert(header::VARY, HeaderValue::from_static("Origin"));
            }
        }
        return res;
    }
    if (template == "/embed/quota" || template == "/docs/api/search") && method == Method::GET {
        return next.run(req).await;
    }
    if template == "/api/cursor-cli/{*path}" {
        if cross {
            return error(StatusCode::FORBIDDEN, "Untrusted origin");
        }
        return next.run(req).await;
    }
    if template.starts_with("/dashboard/providers/services/{name}/embed") {
        return next.run(req).await;
    }
    if template.ends_with("/{*unmapped}") && method == Method::OPTIONS {
        return next.run(req).await;
    }
    if relay::matches(&path) {
        // Relay uses its own credentials, after the common host, origin and peer checks.
        let mut response = next.run(req).await;
        if cross && let Some(origin) = origin {
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            response
                .headers_mut()
                .append(header::VARY, HeaderValue::from_static("Origin"));
        }
        return response;
    }
    if template == "/api/oauth/chatgpt/session" && method == Method::POST {
        if !auth::valid(&app, headers) {
            match management::authorize(app, headers, path, client, false).await {
                Ok(None) => (),
                Ok(Some(r)) => return r,
                Err(e) => return internal(e),
            }
        }
        return next.run(req).await;
    }
    if matches!(
        template,
        "/api/vnc-session"
            | "/api/providers/{id}/interception-rules"
            | "/api/settings/proxies/operator-egress"
    ) {
        match management::authorize(app, headers, path, client, true).await {
            Ok(None) => return next.run(req).await,
            Ok(Some(denial)) => return denial,
            Err(e) => return internal(e),
        }
    }
    if matches!(template, "/api/v1/session-leases" | "/v1/session-leases") && method == Method::POST
    {
        return leases::authorize(app, req, client, next).await;
    }
    if matches!(
        template,
        "/api/v1/ws" | "/v1/ws" | "/live-ws" | "/api/telegram/update"
    ) {
        return next.run(req).await;
    }
    if path == "/api/cli/connect" {
        return next.run(req).await;
    }
    if matches!(
        path.as_str(),
        "/api/settings/tier-config" | "/api/settings/cc-discovery-metrics"
    ) {
        match management::authorize(app, headers, path, client, true).await {
            Ok(None) => return next.run(req).await,
            Ok(Some(r)) => return r,
            Err(e) => return internal(e),
        }
    }
    if auth::access::managed(&path) {
        let strict = path.starts_with("/api/relay/") || method == Method::POST;
        let session = auth::valid(&app, headers);
        if !session {
            let decision = if let Some(token) = auth::access::bearer(headers) {
                auth::access::authorize(&app, token, auth::access::required(&path, &method)).await
            } else {
                management::authorize(app.clone(), headers, path.clone(), client, !strict).await
            };
            match decision {
                Ok(None) => {}
                Ok(Some(r)) => return r,
                Err(_) => return auth::access::unavailable(),
            }
        }
        if !session && path == "/api/relay/tokens" && method == Method::POST {
            return management::denied(
                StatusCode::FORBIDDEN,
                "Minting a relay token requires a signed-in dashboard session or the local CLI; API keys and access tokens cannot create new tokens.",
            );
        }
        return next.run(req).await;
    }
    if matches!(
        path.as_str(),
        "/api/auth/mfa/status"
            | "/api/auth/mfa/setup"
            | "/api/auth/mfa/enable"
            | "/api/auth/mfa/disable"
            | "/api/auth/mfa/verify"
    ) {
        if path != "/api/auth/mfa/verify" {
            match management::authorize(app, headers, path, client, true).await {
                Ok(None) => {}
                Ok(Some(denial)) => return denial,
                Err(e) => return internal(e),
            }
        }
        return next.run(req).await;
    }
    if path == "/api/auth/passkey/credentials"
        || path
            .strip_prefix("/api/auth/passkey/credentials/")
            .is_some_and(|id| !id.contains('/'))
    {
        return next.run(req).await;
    }
    if cloud {
        return cloud_agents::guard(app, req, next, client, cross).await;
    }
    if presets::matches(&path) && method == Method::OPTIONS {
        return next.run(req).await;
    }
    if path.starts_with("/api/radar/") {
        if method == Method::OPTIONS {
            return next.run(req).await;
        }
        if radar::disabled() {
            return radar::failure(StatusCode::NOT_FOUND, "Not found");
        }
    }
    if (audio::matches(template)
        || vscode::matches(template)
        || jobs::matches(&path)
        || path.starts_with("/api/gamification/")
        || path == "/api/free-provider-rankings")
        && method == Method::OPTIONS
    {
        let mut res = next.run(req).await;
        if cross && let Some(origin) = origin {
            res.headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            res.headers_mut()
                .append(header::VARY, HeaderValue::from_static("Origin"));
        }
        return res;
    }
    if api && method == Method::OPTIONS {
        let mut response = if path.starts_with("/api/") {
            StatusCode::OK
        } else {
            StatusCode::NO_CONTENT
        }
        .into_response();
        let h = response.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS,HeaderValue::from_static("Authorization, Content-Type, X-API-Key, X-Goog-Api-Key, Anthropic-Version, Anthropic-Beta, X-Session-Id, X-Omniroute-Session-Id, X-Request-Id, Idempotency-Key, X-Omniroute-No-Cache"));
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
        if let Some(origin) = origin.filter(|_| path != "/a2a" || cross) {
            h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        }
        return response;
    }
    // Reuse this request's read transaction for dashboard settings. Only
    // attach the masked projection after the normal authorization checks.
    let dashboard_read =
        (method == Method::GET && path == "/api/settings" && auth::valid(&app, headers))
            .then(|| app.clone());
    let (settings, require_key, view) = match app
        .store
        .read(move |db| {
            let tx = db.unchecked_transaction()?;
            let mut settings = dashboard::values(&tx, "settings")?;
            if env::var("OMNIROUTE_CONTAINER").as_deref() == Ok("1") {
                settings.insert("requireLogin".into(), Value::Bool(true));
            }
            let require_key = flags::require_key(&tx)?;
            let view = dashboard_read
                .map(|app| {
                    settings_view::render(&tx, settings.clone(), app.server.as_ref().unwrap(), true)
                })
                .transpose()?;
            Ok((settings, require_key, view))
        })
        .await
    {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key")?.to_str().ok())
        .or_else(|| headers.get("x-goog-api-key")?.to_str().ok());
    let master = app
        .key
        .as_ref()
        .zip(token)
        .is_some_and(|(k, t)| bool::from(k.as_bytes().ct_eq(t.as_bytes())));
    if cross && token.is_none() {
        return error(
            StatusCode::UNAUTHORIZED,
            "Cross-origin requests require an API key",
        );
    }
    let logged = auth::valid(&app, headers);
    let remote = if !logged
        && auth::access::remote(&path, &method)
        && let Some(bearer) = auth::access::bearer(headers)
    {
        match auth::access::authorize(&app, bearer, auth::access::required(&path, &method)).await {
            Ok(None) => true,
            Ok(Some(response)) => return response,
            Err(_) => return auth::access::unavailable(),
        }
    } else {
        false
    };
    let public = path == "/metrics"
        || video::internal(&path)
        || matches!(
            path.as_str(),
            "/api/health"
                | "/api/docs"
                | "/api/auth/login"
                | "/api/auth/status"
                | "/api/auth/logout"
                | "/api/init"
        )
        || (method == Method::GET
            && matches!(
                path.as_str(),
                "/api/auth/sso/config"
                    | "/authorize"
                    | "/api/auth/oidc/login"
                    | "/api/auth/oidc/callback"
                    | "/api/settings/require-login"
                    | "/api/monitoring/health"
                    | "/api/free-tier/summary"
            ));
    // API-key MCP requests are stateless and restricted to the intersection
    // of server and key compression scopes. Dashboard sessions stay separate.
    let restart = path == "/api/mcp/restart";
    let keyed_mcp = (path == "/api/mcp/stream" || (restart && !logged))
        && method == Method::POST
        && token.is_some();
    if keyed_mcp {
        let caller = if master {
            (!restart).then(mcp::Caller::master)
        } else {
            let key = token.unwrap_or_default().to_owned();
            match app
                .store
                .run(move |db| {
                    let policy = match keys::authorize_client(
                        db,
                        key,
                        None,
                        true,
                        false,
                        (client, if restart {"/api/mcp/restart"} else {"/api/mcp/stream"}),
                    )? {
                        Ok(p) => p,
                        Err(r) => return Ok(Err(r)),
                    };
                    if let Some(denial) = policy.budget_denial {
                        return Ok(Err(denial.response(false)));
                    }
                    let raw: Option<String> = db
                        .query_row(
                            "SELECT scopes FROM api_keys WHERE id=? AND is_active=1",
                            [&policy.id],
                            |r| r.get(0),
                        )
                        .optional()?
                        .flatten();
                    let scopes = raw
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or(Value::Null);
                    if restart {
                        if !scopes.as_array().is_some_and(|a| a.iter().any(|s| matches!(s.as_str(),Some("mcp:connect"|"manage"|"admin")))) {
                            return Ok(Err(error(StatusCode::FORBIDDEN,"API key lacks 'mcp:connect' (or 'manage') scope. Enable it in the API Keys dashboard.")));
                        }
                        return Ok(Ok(None));
                    }
                    Ok(Ok(Some(mcp::Caller::compression(policy.id, &scopes))))
                })
                .await
            {
                Ok(Ok(c)) => c,
                Ok(Err(r)) => return r,
                Err(e) => return internal(e),
            }
        };
        if let Some(caller) = caller {
            if caller.scopes.is_empty() {
                return error(StatusCode::FORBIDDEN, "Missing required MCP scope");
            }
            req.extensions_mut().insert(caller);
        }
    } else if presets::matches(&path) {
        if let Some(k) = token.filter(|_| !master) {
            let key = k.to_owned();
            match app
                .store
                .run(move |db| keys::authorize(db, key, None, false))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(_)) => return presets::denied(&path, "Invalid API key"),
                Err(e) => return internal(e),
            }
        } else if !master
            && !logged
            && (require_key
                || settings.get("requireApiKey") == Some(&Value::Bool(true))
                || (!initial(&settings)
                    && settings.get("requireLogin") != Some(&Value::Bool(false))))
        {
            return presets::denied(&path, "Authentication required");
        }
    } else if api && !master && !(path == "/api/v1/combos" && logged && token.is_none()) {
        let require = require_key
            || settings.get("requireApiKey") == Some(&Value::Bool(true))
            || app.key.is_some()
            || (method == Method::GET
                && settings.get("requireAuthForModels") == Some(&Value::Bool(true)));
        if let Some(key) = token {
            let session = headers
                .get("x-session-id")
                .or_else(|| headers.get("x-omniroute-session-id"))
                .and_then(|s| s.to_str().ok())
                .map(String::from);
            let k = key.to_owned();
            let count = method == Method::POST;
            let anthropic =
                path.ends_with("/v1/messages") || headers.contains_key("anthropic-version");
            let endpoint = vscode::endpoint(&path).to_owned();
            match app
                .store
                .run(move |db| {
                    keys::authorize_client(db, k, session, count, anthropic, (client, &endpoint))
                })
                .await
            {
                Ok(Ok(policy)) => {
                    if let Some(denial) = &policy.budget_denial
                        && ![
                            "/chat/completions",
                            "/messages",
                            "/responses",
                            "/completions",
                        ]
                        .iter()
                        .any(|endpoint| path.ends_with(endpoint))
                    {
                        return denial.response(false);
                    }
                    req.extensions_mut().insert(policy);
                }
                Ok(Err(response)) => return response,
                Err(e) => return internal(e),
            }
        } else if require && !logged {
            return error(StatusCode::UNAUTHORIZED, "Missing API key");
        }
    } else if !api
        // Federation endpoints authenticate their own connected server bearer token.
        && !matches!(path.as_str(),"/api/gamification/federation/leaderboard"|"/api/gamification/federation/score")
        && !public
        && !remote
        && !logged
        && !initial(&settings)
        && settings.get("requireLogin") != Some(&Value::Bool(false))
    {
        let mut denied = error(StatusCode::UNAUTHORIZED, "Authentication required");
        if path == "/api/admin/concurrency" {
            denied.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            );
        }
        return denied;
    }
    if matches!(path.as_str(), "/api/mcp/stream" | "/api/mcp/sse")
        && !logged
        && !keyed_mcp
        && mcp::privileged()
    {
        return error(
            StatusCode::UNAUTHORIZED,
            "Sign in to use privileged MCP tools",
        );
    }
    if let Some(policy) = req
        .extensions()
        .get::<keys::Policy>()
        .filter(|p| p.exclusive)
        && method == Method::POST
    {
        match leases::pin(&app, req.headers(), policy).await {
            Ok(bound) => {
                req.extensions_mut().insert(bound);
            }
            Err(r) => return r,
        }
    }
    if api && master {
        req.extensions_mut().insert(mcp::Caller::master());
    }
    if jobs::matches(&path) {
        let owner = if let Some(policy) = req.extensions().get::<keys::Policy>() {
            Some(policy.id.clone())
        } else if logged || master {
            None
        } else {
            return jobs::unauthorized();
        };
        req.extensions_mut().insert(jobs::Owner(owner));
    }
    let service_logs = path.starts_with("/api/services/") && path.ends_with("/logs");
    let specific_cache = matches!(
        path.as_str(),
        "/api/system/metrics" | "/api/health" | "/api/cli-tools/logs" | "/api/docs"
    ) || (path.starts_with("/api/v1/vscode/") && method == Method::GET);
    let admin_concurrency = path == "/api/admin/concurrency" || path == "/api/v1/muse-code/models";
    let analytics_cache = path == "/api/provider-stats";
    let compression_stats = path == "/api/monitoring/compression";
    let catalog_raw =
        method == Method::GET && path.starts_with("/api/agent-skills/") && path.ends_with("/raw");
    let agent_card = method == Method::GET
        && matches!(
            path.as_str(),
            "/.well-known/agent.json" | "/.well-known/agent-card.json"
        );
    if summary && (logged || settings.get("requireLogin") == Some(&Value::Bool(false))) {
        req.extensions_mut().insert(radar::PrivateUsage);
    }
    if let Some(view) = view {
        req.extensions_mut().insert(view);
    }
    let audit = !api && method != Method::GET;
    let mut response = next.run(req).await;
    if api && let Some(origin) = origin {
        response.headers_mut().insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("X-Omniroute-Cache, X-Omniroute-Idempotent"),
        );
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        response
            .headers_mut()
            .append(header::VARY, HeaderValue::from_static("Origin"));
    }
    let status = response.status().as_u16();
    if audit {
        let result = app
            .store
            .run(move |db| {
                db.execute(
                    "INSERT INTO native_audit(method,path,status,elapsed) VALUES(?,?,?,?)",
                    params![
                        method.as_str(),
                        path,
                        status,
                        t.elapsed().as_millis() as u64
                    ],
                )?;
                db.execute(
                    "DELETE FROM native_audit WHERE id <= (SELECT max(id)-5000 FROM native_audit)",
                    [],
                )?;
                Ok(())
            })
            .await;
        if let Err(e) = result {
            eprintln!("Audit failure: {e}")
        }
    }
    response
        .headers_mut()
        .insert("x-omniroute-backend", HeaderValue::from_static("rust"));
    if (agent_card
        || service_logs
        || specific_cache
        || catalog_raw
        || compression_stats
        || (analytics_cache && response.headers().contains_key("x-analytics-cache")))
        && response.status().is_success()
    {
        return response;
    }
    let cache = if admin_concurrency
        || response
            .headers()
            .get(header::CACHE_CONTROL)
            .is_some_and(|v| v == "private, no-store")
    {
        "private, no-store"
    } else if response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"))
    {
        "no-cache, no-store, no-transform"
    } else {
        "no-store"
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    response
}
mod qdrant;
mod settings_view;
pub fn put(db: &Connection, ns: &str, key: &str, v: &Value) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES(?,?,?)",
        params![ns, key, v.to_string()],
    )?;
    Ok(())
}
async fn settings(
    peer: auth::Peer,
    headers: axum::http::HeaderMap,
    State(app): State<App>,
    method: Method,
    uri: axum::http::Uri,
    view: Option<axum::Extension<settings_view::View>>,
    bytes: axum::body::Bytes,
) -> Response {
    let short = uri.path().ends_with("/require-login");
    if method == Method::GET
        && !short
        && let Some(axum::Extension(view)) = view
    {
        return view.into_response();
    }
    let mut data: Map = if method == Method::GET {
        Map::new()
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(d) => d,
            Err(_) => return bad("Invalid settings"),
        }
    };
    let expected = settings_view::prepare(&mut data, &headers);
    let state = app.clone();
    if method == Method::GET {
        return app
            .store
            .read(move |db| {
                let tx = db.unchecked_transaction()?;
                let old = dashboard::values(&tx, "settings")?;
                if short {
                    return settings_view::login(
                        &tx,
                        &old,
                        auth::valid(&state, &headers),
                        auth::host_operator(auth::address(&peer), &headers),
                    );
                }
                settings_view::render(&tx, old, state.server.as_ref().unwrap(), true)
                    .map(IntoResponse::into_response)
            })
            .await
            .unwrap_or_else(internal);
    }
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            let mut old = dashboard::values(&tx, "settings")?;
            let revision = settings_view::revision(&old);
            if !short && expected.is_some_and(|n| n != revision) {
                return Ok(settings_view::conflict(revision));
            }
            if env::var("OMNIROUTE_CONTAINER").as_deref() == Ok("1") && data.get("requireLogin") == Some(&Value::Bool(false)) {
                return Ok(bad("Container mode requires dashboard login"));
            }
            let new = data.remove(if short { "password" } else { "newPassword" });
            let current = data.remove("currentPassword").unwrap_or_default();
            if short {
                data.retain(|k, _| k == "requireLogin")
            }
            if data.contains_key("password")
                || data.get("requireLogin").is_some_and(|v| !v.is_boolean())
                || data.get("setupComplete").is_some_and(|v| !v.is_boolean())
            {
                return Ok(bad("Invalid security settings"));
            }
            if data
                .get("usageTokenBuffer")
                .is_some_and(|v| !v.as_u64().is_some_and(|n| n <= 50000))
            {
                return Ok(bad(
                    "usageTokenBuffer must be an integer between 0 and 50000",
                ));
            }
            if let Some(denied) = auth::oidc::validate_groups(&tx, &old, &data)? {
                return Ok(denied);
            }
            if let Some(denied)=settings_view::identity_change(&old,&data,&current,new.is_some()){
                return Ok(denied);
            }
            if let Some(mode) = data.get("passkeyMode") {
                if !matches!(mode.as_str(),Some("off"|"on"|"only")){return Ok(bad("Invalid passkey mode"))}
                if mode=="only" && auth::passkeys::remote_count(&tx)?==0 {
                    return Ok((StatusCode::CONFLICT,Json(json!({"error":{
                        "code":"PASSKEY_REQUIRED",
                        "message":"Add a passkey on the dashboard's domain name (not localhost) before enabling passkey-only login"
                    }}))).into_response())
                }
            }
            let issue = new.is_some();
            if let Some(value) = new {
                let Some(pw) = value.as_str().filter(|s| (4..=72).contains(&s.len())) else {
                    return Ok(bad("Password must be 4 to 72 bytes"));
                };
                data.insert("password".into(), json!(bcrypt::hash(pw, 12)?));
                put(
                    &tx,
                    "settings",
                    "sessionsValidAfter",
                    &json!(routing::timestamp()),
                )?;
            }
            if data.get("requireLogin") == Some(&json!(true)) && !issue && !has_password(&old) {
                return Ok(bad("Set a password first"));
            }
            settings_view::write(&tx, &state, &mut old, data)?;
            tx.commit()?;
            if issue {
                return Ok(auth::issue(&state));
            }
            if short {
                return Ok(Json(json!({"success":true})).into_response());
            }
            settings_view::render(db, old, state.server.as_ref().unwrap(), false).map(IntoResponse::into_response)
        })
        .await
        .unwrap_or_else(internal)
}
async fn catalog(State(app): State<App>) -> Response {
    match app.current().await {
        Ok(s) => {
            let models: Vec<_> = s
                .routes
                .catalog(&s.combos)
                .into_iter()
                .map(|mut v| {
                    v["fullModel"] = v["id"].clone();
                    v["provider"] = v["owned_by"].clone();
                    v["model"] = v["root"].clone();
                    v["alias"] = s
                        .routes
                        .aliases
                        .get(v["id"].as_str().unwrap_or_default())
                        .map(|a| json!(a))
                        .unwrap_or_else(|| v["root"].clone());
                    v["available"] = true.into();
                    v
                })
                .collect();
            Json(json!({"models":models})).into_response()
        }
        Err(e) => internal(e),
    }
}
pub fn rows(db: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut stmt = db.prepare(sql)?;
    Ok(stmt
        .query_map(params, |r| admin::row_value(r, false))?
        .collect::<rusqlite::Result<_>>()?)
}
pub(crate) fn positive(key: &str, fallback: u32) -> u32 {
    env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(fallback)
}
pub(super) fn call_retention() -> u32 {
    positive("CALL_LOG_RETENTION_DAYS", 7)
}
fn storage_health(data: &std::path::Path, days: u32) -> Value {
    let data = data.canonicalize().unwrap_or_else(|_| data.to_path_buf());
    let file = data.join("storage.sqlite");
    let size = file.metadata().map(|m| m.len()).unwrap_or_default();
    let display = |p: &std::path::Path| {
        env::var_os("HOME")
            .and_then(|h| p.strip_prefix(h).ok())
            .map_or_else(|| p.to_path_buf(), |v| std::path::Path::new("~").join(v))
    };
    let mut times = Vec::new();
    for (folder, prefixes) in [
        ("backups", &["manual-", "pre-restore-"][..]),
        ("db_backups", &["db_"][..]),
    ] {
        for entry in std::fs::read_dir(data.join(folder))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".sqlite")
                && prefixes.iter().any(|p| name.starts_with(p))
                && entry.file_type().is_ok_and(|v| v.is_file())
                && let Ok(ts) = entry.metadata().and_then(|m| m.modified())
            {
                times.push(chrono::DateTime::<chrono::Utc>::from(ts));
            }
        }
    }
    json!({"driver":"sqlite","dbPath":display(&file),"sizeBytes":size,"dataDir":display(&data),"backupCount":times.len(),"lastBackupAt":times.iter().max(),
        "retentionDays":{"app":positive("APP_LOG_RETENTION_DAYS",7),"call":days},
        "tableMaxRows":{"callLogs":positive("CALL_LOGS_TABLE_MAX_ROWS",100000),"proxyLogs":positive("PROXY_LOGS_TABLE_MAX_ROWS",100000)}})
}
async fn info(State(app): State<App>, uri: axum::http::Uri) -> Response {
    let server = app.server.as_ref().unwrap();
    let uptime = server.started.elapsed().as_secs();
    let data = server.data.clone();
    let crypto = server.storage.len() >= 32;
    let (pace, inflight) = if uri.path() == "/api/monitoring/health" {
        (server.pace.overview().await, server.cache.inflight().await)
    } else {
        (Value::Null, 0)
    };
    let admission = server.admission.stats();
    let handle = move |db: &rusqlite::Connection| -> Result<Response> {
        let value = match uri.path() {
            "/api/init" => return Ok(Json(json!({"initialized":true})).into_response()),
            "/api/provider-metrics" => observability::provider_metrics(db)?,
            "/api/audit" => {
                let logs = rows(
                    db,
                    "SELECT *,created timestamp,method action,path target,path target_name,'rust' source FROM native_audit ORDER BY id DESC LIMIT 500",
                    [],
                )?;
                json!({"logs":logs,"entries":logs,"total":logs.len()})
            }
            "/api/storage/health" => {
                let mut storage = storage_health(&data, database::retention(db)?);
                storage["backupRetention"] = backup::retention_summary(db)?;
                storage
            }
            _ => {
                let (configured,active):(u32,u32)=db.query_row("SELECT count(distinct provider),count(distinct provider) FILTER(WHERE is_active=1) FROM provider_connections",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
                let health = resilience::health(db)?;
                let settings = dashboard::values(db, "settings")?;
                let locks = rows(db, "SELECT * FROM domain_lockout_state", [])?;
                let mut local = json!({});
                for row in rows(
                    db,
                    "SELECT provider,test_status,last_health_check_at FROM provider_connections WHERE provider IN ('ollama','lmstudio','localai') AND is_active=1",
                    [],
                )? {
                    let name = row["provider"].as_str().unwrap().to_owned();
                    local[name] = row;
                }
                let mut summary = json!({
                    "status":"healthy","timestamp":chrono::Utc::now(),
                    "system":{"uptime":uptime,"pid":std::process::id(),"platform":std::env::consts::OS,"version":env!("CARGO_PKG_VERSION"),"nodeVersion":"Rust"},
                    "providerSummary":{"catalogCount":config::catalog_count(),"configuredCount":configured,"activeCount":active,"monitoredCount":health.as_object().map_or(0,|v|v.len())},
                    "providerHealth":health,"localProviders":local,"lockouts":locks,"rateLimitStatus":pace,
                    "dedup":{"inflightRequests":inflight},"cryptography":{"status":if crypto{"healthy"}else{"missing_or_invalid"},"provider":"aes-256-gcm"},
                    "setupComplete":settings.get("setupComplete")==Some(&json!(true))
                });
                if uri.path() == "/api/monitoring/health" {
                    observability::health(db, &mut summary, admission, uptime)?;
                }
                summary
            }
        };
        Ok(Json(value).into_response())
    };
    app.store.run(handle).await.unwrap_or_else(internal)
}

async fn lifecycle(
    State(app): State<App>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Sign in to manage the server");
    }
    let restart = uri.path() == "/api/restart";
    let shutdown = &app.server.as_ref().unwrap().shutdown;
    if !shutdown.send_if_modified(|value| {
        if value.is_some() {
            return false;
        }
        *value = Some(if restart {
            Shutdown::Restart
        } else {
            Shutdown::Stop
        });
        true
    }) {
        return error(StatusCode::CONFLICT, "Shutdown in progress");
    }
    Json(if restart {
        json!({"status":"restarting"})
    } else {
        json!({"success":true,"message":"Shutting down..."})
    })
    .into_response()
}

async fn update_alias(State(app): State<App>, Json(body): Json<Value>) -> Response {
    let text = |key: &str, max| {
        body[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= max)
            .map(str::to_owned)
    };
    let (Some(model), Some(alias)) = (text("model", 512), text("alias", 200)) else {
        return bad("Model and alias required");
    };
    app.store
        .run(move |db| {
            let tx = db.unchecked_transaction()?;
            if dashboard::values(&tx, "modelAliases")?
                .iter()
                .any(|(k, v)| k != &model && *v == alias)
            {
                return Ok(bad("Alias already in use"));
            }
            put(&tx, "modelAliases", &model, &json!(alias))?;
            tx.commit()?;
            Ok(Json(json!({"success":true,"model":model,"alias":alias})).into_response())
        })
        .await
        .unwrap_or_else(internal)
}
