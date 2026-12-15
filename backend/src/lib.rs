#[cfg(test)]
mod paired;
#[cfg(test)]
use paired::endpoint;
#[cfg(not(test))]
fn endpoint(url: &str) -> &str {
    url
}

mod accounts;
mod admin;
mod agents;
mod intelligence;
mod signatures;
mod stdio;
pub use stdio::serve as mcp_stdio;
mod auth;
mod backup;
mod billing;
mod bootstrap;
mod transfer;
pub use transfer::import_typescript;
mod bridge;
mod cache;
mod catalog;
mod cli;
mod cloud_sync;
mod combo_trace;
mod compat;
mod compression;
mod config;
mod connections;
mod console;
mod conversations;
mod dashboard;
mod database;
mod db;
mod egress;
mod favicon;
mod flags;
mod gamification;
mod handoff;
mod ip_filter;
mod job_registry;
mod jobs;
mod keys;
mod kiro;
mod log_export;
mod maintenance;
mod mcp;
mod memory;
mod native;
mod oauth;
mod openrouter;
mod operations;
mod pace;
mod payload;
mod preferences;
mod presets;
mod price_sync;
mod provider_http;
mod provider_options;
mod providers;
mod proxy;
mod quota;
mod radar;
mod reasoning;
mod registered;
mod reports;
mod resilience;
mod routing;
mod search;
mod skills;
mod tasks;
mod teams;
mod tools;
mod translate;
mod tunnel;
mod update;
pub use update::Shutdown;
mod usage;
mod validation;
mod versions;
mod workbench;

use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use config::Config;
use dashboard::{Secrets, Snapshot};
use db::Store;
use routing::Counters;
use serde_json::{Value, json};
use std::{env, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, RwLock};

/// Injected only by the route test harness, never from an HTTP header or production config.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct AudioFixturePort(pub u16);

struct Gateway {
    server: Option<bootstrap::Server>,
    store: Store,
    shared: Option<Arc<Secrets>>,
    snapshot: RwLock<Arc<Snapshot>>,
    counters: Mutex<Counters>,
    diagnostic_requests: std::sync::Mutex<std::collections::VecDeque<Value>>,
    client: reqwest::Client,
    key: Option<String>,
}
type App = Arc<Gateway>;

impl Gateway {
    async fn current(&self) -> Result<Arc<Snapshot>> {
        if let Some(s) = &self.shared {
            let secrets = s.clone();
            let native = self.server.is_some();
            self.store
                .read(move |db| Ok(Arc::new(dashboard::load(db, &secrets, native)?)))
                .await
        } else {
            Ok(self.snapshot.read().await.clone())
        }
    }
}
fn error(status: StatusCode, msg: impl ToString) -> Response {
    (status,Json(json!({"error":{"message":msg.to_string(),"type":if status.is_server_error(){"server_error"}else{"invalid_request_error"},"code":status.as_u16()}}))).into_response()
}
fn bad(msg: impl ToString) -> Response {
    error(StatusCode::BAD_REQUEST, msg)
}
fn internal(err: anyhow::Error) -> Response {
    eprintln!("Backend error: {err}");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Backend operation failed",
    )
}
fn unsupported() -> Response {
    let mut r = error(
        StatusCode::NOT_IMPLEMENTED,
        "Unsupported route or configuration",
    );
    r.headers_mut()
        .insert("x-omniroute-unhandled", HeaderValue::from_static("1"));
    r
}

async fn authenticate(State(app): State<App>, req: Request, next: Next) -> Response {
    if app.server.is_some() {
        return native::guard(app, req, next).await;
    }
    if let Some(secret) = &app.key {
        let headers = req.headers();
        let key = headers
            .get("authorization")
            .and_then(|s| s.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .or_else(|| headers.get("x-api-key")?.to_str().ok())
            .or_else(|| headers.get("x-goog-api-key")?.to_str().ok())
            .unwrap_or("");
        if !bool::from(key.as_bytes().ct_eq(secret.as_bytes())) {
            return error(StatusCode::UNAUTHORIZED, "Invalid API key");
        }
    }
    let mut r = next.run(req).await;
    r.headers_mut()
        .insert("x-omniroute-backend", HeaderValue::from_static("rust"));
    r
}
// Health, Gemini and routing use only configured models. The public OpenAI
// list and dashboard picker also show keyless defaults on a fresh install.
fn visible_models(s: &Snapshot, policy: Option<&keys::Policy>) -> Vec<Value> {
    model_rows(s, policy, false)
}
fn model_rows(s: &Snapshot, policy: Option<&keys::Policy>, include_defaults: bool) -> Vec<Value> {
    if let Some(names) = policy.and_then(|p| p.quotas.models.as_ref()) {
        let created = routing::timestamp();
        return names.iter().filter(|name|policy.is_none_or(|p|p.restrictions.visible(true)&&p.allows_combo(name))).map(|name|json!({"id":name,"object":"model","created":created,"owned_by":"combo","root":name,"parent":null,"permission":[]})).collect();
    }
    let mut data = if include_defaults
        && s.default_catalog
        && policy
            .is_none_or(|p| p.connections.is_empty() && p.groups.is_none() && p.provider.is_none())
    {
        catalog::defaults(s)
    } else {
        s.routes.catalog(&s.combos)
    };
    let mut seen = std::collections::HashSet::new();
    data.retain(|row| {
        let id = row["id"].as_str().unwrap_or_default();
        seen.insert(id.to_owned())
            && policy.is_none_or(|p| {
                let combo = row["owned_by"] == "combo";
                p.restrictions.visible(combo)
                    && (if combo {
                        p.allows_combo(id)
                    } else {
                        p.allows(id)
                    })
                    && p.groups.as_ref().is_none_or(|g| {
                        row["owned_by"] == "combo"
                            || id.split_once('/').is_some_and(|(prefix, model)| {
                                g.target(row["owned_by"].as_str().unwrap_or(prefix), prefix, model)
                            })
                    })
                    && p.provider
                        .as_ref()
                        .is_none_or(|name| row["owned_by"] == *name)
                    && (p.connections.is_empty()
                        || row["owned_by"] == "combo"
                        || s.routes.providers.iter().any(|provider| {
                            row["owned_by"] == provider.id
                                && provider
                                    .connection
                                    .as_ref()
                                    .is_some_and(|c| p.connections.contains(c))
                        }))
            })
    });
    catalog::discovery::enrich(s, data, policy)
}
async fn models(State(app): State<App>, policy: Option<axum::Extension<keys::Policy>>) -> Response {
    match app.current().await {
        Ok(s) => Json(json!({"object":"list","data":model_rows(&s,policy.as_deref(),true)}))
            .into_response(),
        Err(e) => internal(e),
    }
}
pub fn gateway(config: Option<&str>, key: Option<String>) -> Result<Router> {
    let shared_db = env::var("OMNIROUTE_DASHBOARD_DB").ok();
    open(
        config,
        key,
        shared_db,
        env::var("STORAGE_ENCRYPTION_KEY").ok(),
    )
}

pub fn open(
    config: Option<&str>,
    key: Option<String>,
    shared_db: Option<String>,
    password: Option<String>,
) -> Result<Router> {
    build(config, key, shared_db, password, None)
}
pub fn server(
    data: &std::path::Path,
    port: u16,
) -> Result<(Router, tokio::sync::watch::Sender<Option<Shutdown>>)> {
    let state = bootstrap::init(data, port)?;
    let signal = state.shutdown.clone();
    let router = build(
        None,
        env::var("OMNIROUTE_API_KEY")
            .ok()
            .filter(|v| !v.trim().is_empty()),
        Some(data.join("storage.sqlite").to_string_lossy().into_owned()),
        Some(state.storage.clone()),
        Some(state),
    )?;
    Ok((router, signal))
}
fn build(
    config: Option<&str>,
    key: Option<String>,
    shared_db: Option<String>,
    password: Option<String>,
    server: Option<bootstrap::Server>,
) -> Result<Router> {
    let state = build_state(config, key, shared_db, password, server)?;
    router(state)
}
fn build_state(
    config: Option<&str>,
    key: Option<String>,
    shared_db: Option<String>,
    password: Option<String>,
    server: Option<bootstrap::Server>,
) -> Result<App> {
    let mut cfg: Config = serde_json::from_str(config.unwrap_or("{}"))?;
    ensure!(
        server.is_some()
            || shared_db.is_none()
            || (config.is_none() && key.as_ref().is_some_and(|s| !s.is_empty())),
        "Dashboard mode needs a private service token and no JSON config"
    );
    let providers = cfg.providers(config.is_none() && shared_db.is_none())?;
    let routes = routing::Routes {
        providers,
        default: cfg.default_provider,
        aliases: cfg.aliases,
    };
    let shared = if shared_db.is_some() {
        Some(Arc::new(Secrets::new(password)?))
    } else {
        None
    };
    let path = shared_db
        .or(cfg.database)
        .unwrap_or_else(|| ":memory:".into());
    let (store, combos) = Store::open(&path, cfg.combos, shared.is_some(), server.is_some())?;
    routes.validate(&combos)?;
    let seconds = cfg.timeout_seconds.unwrap_or(120);
    ensure!(
        (1..=3600).contains(&seconds),
        "timeout_seconds must be 1..3600"
    );
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(seconds))
        .build()?;
    let state = Arc::new(Gateway {
        server,
        shared,
        store,
        snapshot: RwLock::new(Arc::new(Snapshot {
            default_catalog: false,
            routes,
            combos,
            reasoning: vec![],
            capabilities: Default::default(),
            filters: Default::default(),
            mappings: vec![],
            fallbacks: Default::default(),
            settings: Default::default(),
        })),
        counters: Mutex::default(),
        diagnostic_requests: Default::default(),
        client,
        key,
    });
    Ok(state)
}
fn probe(stopping: bool) -> Response {
    let (status, body) = if stopping {
        (StatusCode::SERVICE_UNAVAILABLE, "stopping\n")
    } else {
        (StatusCode::OK, "ok\n")
    };
    (
        status,
        [
            ("cache-control", "no-store"),
            ("content-length", &body.len().to_string()),
        ],
        body,
    )
        .into_response()
}

async fn ping(State(app): State<App>) -> Response {
    let start = std::time::Instant::now();
    match app.store.ping().await {
        Ok(true) => (
            [("cache-control", "no-store, no-cache, must-revalidate")],
            Json(json!({
                "status": "ok",
                "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "latencyMs": start.elapsed().as_millis()
            })),
        ).into_response(),
        result => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"error","error":if result.is_err() { "ping_failed" } else { "db_query_failed" }})),
        ).into_response(),
    }
}

async fn readiness(State(app): State<App>) -> Response {
    // Startup completes before the listener begins accepting requests.
    probe(
        app.server
            .as_ref()
            .is_some_and(|server| server.shutdown.borrow().is_some()),
    )
}

fn router(state: App) -> Result<Router> {
    let mut app = admin::router()
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/status", get(auth::status))
        .route("/api/auth/logout", post(auth::logout));
    for prefix in ["/v1", "/v1/v1", "/api/v1", ""] {
        if !prefix.is_empty() {
            app = app
                .route(prefix, get(models))
                .route(&format!("{prefix}/"), get(models))
        }
        app = app.route(&format!("{prefix}/models"), get(catalog::filters::get_list));
        if state.server.is_some() && !prefix.is_empty() {
            app = catalog::discovery::routes(app, prefix);
        }
        let alias = post(proxy::forward);
        let alias = if state.server.is_some() {
            alias.get(providers::media)
        } else {
            alias
        };
        app = app.route(&format!("{prefix}/multimodal-embeddings"), alias);
        for endpoint in proxy::PATHS {
            if state.server.is_some() && *endpoint == "search" {
                continue;
            }
            let mut handler = post(proxy::forward);
            if state.server.is_some()
                && *endpoint == "responses"
                && matches!(prefix, "/v1" | "/api/v1")
            {
                handler = handler.get(native::responses_ws::upgrade);
            }
            if state.server.is_some()
                && matches!(
                    *endpoint,
                    "embeddings"
                        | "images/generations"
                        | "music/generations"
                        | "videos/generations"
                )
            {
                handler = handler.get(providers::media);
            }
            app = app.route(&format!("{prefix}/{endpoint}"), handler);
        }
        for endpoint in ["chat/completions", "embeddings", "images/generations"] {
            app = app.route(
                &format!("{prefix}/providers/{{provider}}/{endpoint}"),
                post(proxy::forward),
            );
        }
    }
    if state.server.is_some() {
        bridge::start(&state);
        price_sync::start(&state);
        catalog::openrouter_stats::start(&state);
        intelligence::start(&state);
        maintenance::start(&state);
        job_registry::start(&state);
        jobs::start(&state);
        app = app.merge(native::routes());
    }
    let mut app = app
        .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .route(
            "/health",
            get(|| async { Json(json!({"status":"ok","version":env!("CARGO_PKG_VERSION")})) }),
        )
        .route("/api/health/ping", get(ping))
        .route("/healthz", get(readiness))
        .route("/readyz", get(readiness))
        .route("/livez", get(|| async { probe(false) }))
        .with_state(state.clone());
    if state.server.is_some() {
        let dir = env::var_os("OMNIROUTE_UI")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::current_exe()
                    .ok()?
                    .parent()
                    .map(|p| p.join("dashboard"))
                    .filter(|p| p.join("index.html").is_file())
            })
            .unwrap_or_else(|| "frontend/dist".into());
        if !dir.join("index.html").is_file() {
            eprintln!(
                "Dashboard missing. Build with npm --prefix frontend run build or set OMNIROUTE_UI."
            );
        }
        // Bookmarks from the desktop build must not enter a missing SPA route.
        for path in [
            "/dashboard/tools/agent-bridge",
            "/dashboard/tools/traffic-inspector",
            "/dashboard/system/mitm-proxy",
            "/dashboard/discovery",
        ] {
            for url in [path.to_owned(), format!("{path}/")] {
                app = app.route(
                    &url,
                    get(|| async { axum::response::Redirect::temporary("/dashboard") }),
                );
            }
        }
        let index = tower_http::services::ServeFile::new(dir.join("index.html"));
        app = app
            .route_service("/", index.clone())
            .route_service("/home", index.clone())
            .route_service("/dashboard", index.clone())
            .route_service("/dashboard/{*rest}", index.clone())
            .route_service("/login", index.clone())
            .route_service("/forgot-password", index.clone())
            .route_service("/callback", index)
            .fallback_service(tower_http::services::ServeDir::new(dir));
        return Ok(app);
    }
    if let Ok(origin) = env::var("CORS_ORIGIN") {
        app = app.layer(
            tower_http::cors::CorsLayer::new()
                .allow_origin(origin.parse::<HeaderValue>()?)
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any),
        );
    }
    Ok(app)
}
