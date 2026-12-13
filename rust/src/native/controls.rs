use super::*;
use axum::{body::Bytes, extract::Path, http::Uri, middleware};
pub(crate) mod settings;
pub(crate) mod suites;
const SERVICES: [&str; 8] = [
    "9router",
    "cliproxy",
    "bifrost",
    "dario",
    "llmlingua",
    "openwa",
    "mux",
    "singbox",
];
pub(super) fn routes() -> Router<App> {
    let mut services = Router::new();
    for tool in SERVICES {
        for (name, col) in [
            ("auto-start", "auto_start"),
            ("auto-restart-adopted", "auto_restart_adopted"),
            ("provider-expose", "provider_expose"),
        ] {
            if col == "provider_expose" && !matches!(tool, "9router" | "cliproxy") {
                continue;
            }
            services = services.route(
                &format!("/api/services/{tool}/{name}"),
                post(move |State(app): State<App>, body: Bytes| toggle(app, tool, col, body)),
            );
        }
    }
    services
        .route_layer(middleware::from_fn(direct_local))
        .route(
            "/api/settings/tier-config",
            get(settings::tier).put(settings::tier),
        )
        .route("/api/settings/cc-discovery-metrics", get(settings::metrics))
        .route(
            "/api/upstream-proxy/{providerId}",
            get(upstream).put(upstream).delete(upstream),
        )
        .route("/api/evals/suites", post(suites::create))
        .route(
            "/api/evals/suites/{suiteId}",
            get(suites::item).put(suites::item).delete(suites::item),
        )
        .route("/api/docs/codex-cli", get(codex_guide))
        .route("/api/health", get(health))
}
async fn codex_guide() -> Json<Value> {
    let content = include_str!("../../../docs/guides/CODEX-CLI-CONFIGURATION.md");
    Json(json!({"content":content}))
}
async fn health() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")],
        Json(json!({"status":"ok","timestamp":stamp()})),
    )
}
fn stamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
async fn toggle(app: App, tool: &'static str, col: &'static str, body: Bytes) -> Response {
    let bad = |msg: &str| management::denied(StatusCode::BAD_REQUEST, msg);
    let Ok(data) = serde_json::from_slice::<Value>(&body) else {
        return bad("Invalid JSON body");
    };
    let Some(enabled) = data["enabled"].as_bool() else {
        let (expected, value) = if data.is_object() {
            ("boolean", data.get("enabled"))
        } else {
            ("object", Some(&data))
        };
        return bad(&format!(
            "Invalid input: expected {expected}, received {}",
            validation::kind(value)
        ));
    };
    app.store
        .run(move |db| write_toggle(db, tool, col, enabled))
        .await
        .unwrap_or_else(internal)
}
fn write_toggle(
    db: &rusqlite::Connection,
    tool: &str,
    col: &str,
    enabled: bool,
) -> Result<Response> {
    // Both identifiers come exclusively from the fixed registration table.
    let sql = format!(
        "INSERT INTO version_manager(tool,{col}) VALUES(?,?) ON CONFLICT(tool) DO UPDATE SET {col}=excluded.{col},updated_at=datetime('now')"
    );
    db.execute(&sql, params![tool, enabled])?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn upstream(
    State(app): State<App>,
    Path(id): Path<String>,
    method: Method,
    raw: Bytes,
) -> Response {
    let mut patch = None;
    if method == Method::PUT {
        let Ok(data) = serde_json::from_slice::<Value>(&raw) else {
            return bad("Invalid JSON body");
        };
        let mut issues = vec![];
        for (field, allowed) in [
            ("mode", &["native", "cliproxyapi", "dario", "fallback"][..]),
            ("fallbackBackend", &["cliproxyapi", "dario"][..]),
        ] {
            if data
                .get(field)
                .is_some_and(|v| !v.as_str().is_some_and(|v| allowed.contains(&v)))
            {
                issues.push(validation::choice(field, allowed));
            }
        }
        if !data.is_object() || data.get("enabled").is_some_and(|v| !v.is_boolean()) {
            let (field, kind, v) = if data.is_object() {
                ("enabled", "boolean", data.get("enabled"))
            } else {
                ("", "object", Some(&data))
            };
            issues.push(json!({"field":field,"message":format!("Invalid input: expected {kind}, received {}",validation::kind(v))}));
        }
        if !issues.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"message":"Invalid request","details":issues})),
            )
                .into_response();
        }
        let mode = data["mode"].as_str().unwrap_or("native");
        let fallback = data["fallbackBackend"].as_str().unwrap_or("cliproxyapi");
        if (mode == "dario" || mode == "fallback" && fallback == "dario")
            && id != "claude"
            && !id.starts_with("anthropic-compatible-cc-")
        {
            let msg = format!(
                "Dario only proxies Claude-Code-shaped traffic (it authenticates via a Claude Pro/Max subscription, not a per-provider credential) — \"{id}\" can't be routed through it."
            );
            return (StatusCode::BAD_REQUEST, Json(json!({"error":msg}))).into_response();
        }
        patch = Some((
            mode.to_owned(),
            data["enabled"].as_bool().unwrap_or(true),
            fallback.to_owned(),
        ));
    }
    app.store
        .run(move |db| proxy_view(db, id, method, patch))
        .await
        .unwrap_or_else(internal)
}
fn proxy_view(
    db: &rusqlite::Connection,
    id: String,
    method: Method,
    patch: Option<(String, bool, String)>,
) -> Result<Response> {
    if method == Method::DELETE {
        let n = db.execute(
            "DELETE FROM upstream_proxy_config WHERE provider_id=?",
            [id],
        )?;
        return Ok(Json(json!({"deleted":n!=0})).into_response());
    }
    if let Some((mode, enabled, fallback)) = patch {
        db.execute("INSERT INTO upstream_proxy_config(provider_id,mode,enabled,fallback_backend) VALUES(?,?,?,?)
              ON CONFLICT(provider_id) DO UPDATE SET mode=excluded.mode,enabled=excluded.enabled,
              fallback_backend=excluded.fallback_backend,updated_at=datetime('now'),family='auto',
              native_priority=1,cliproxyapi_priority=2,cliproxyapi_model_mapping=NULL",params![id,mode,enabled,fallback])?;
    }
    let result=db.query_row("SELECT id,provider_id,mode,cliproxyapi_model_mapping,native_priority,cliproxyapi_priority,enabled,family,fallback_backend,created_at,updated_at FROM upstream_proxy_config WHERE provider_id=?",[id],|row|{
            let mapping=row.get::<_,Option<String>>(3)?.and_then(|s|serde_json::from_str::<Value>(&s).ok());
            Ok(json!({"id":row.get::<_,i64>(0)?,"providerId":row.get::<_,String>(1)?,"mode":row.get::<_,String>(2)?,
                "cliproxyapiModelMapping":mapping,"nativePriority":row.get::<_,i64>(4)?,"cliproxyapiPriority":row.get::<_,i64>(5)?,
                "enabled":row.get::<_,bool>(6)?,"family":row.get::<_,String>(7)?,"fallbackBackend":row.get::<_,String>(8)?,
                "createdAt":row.get::<_,String>(9)?,"updatedAt":row.get::<_,String>(10)?}))
        }).optional()?.unwrap_or_else(||json!({"mode":"native","enabled":false,"fallbackBackend":"cliproxyapi"}));
    Ok(Json(result).into_response())
}

// The two Next.js catch-all routes serve JSON, including for unknown write paths.
pub(super) fn missing_routes() -> Router<App> {
    let mut r = Router::new();
    for path in ["/api/{*unmapped}", "/api/v1/{*unmapped}", "/v1/{*unmapped}"] {
        r = r.route(
            path,
            get(unknown)
                .post(unknown)
                .put(unknown)
                .delete(unknown)
                .patch(unknown)
                .options(|| async { (CORS, ()) }),
        );
    }
    r
}
async fn unknown(uri: Uri) -> Response {
    let path = uri.path();
    let path = if let Some((prefix, _)) = path.split_once("/vscode/") {
        format!("{prefix}/vscode/[redacted]")
    } else {
        path.to_owned()
    };
    (StatusCode::NOT_FOUND,CORS,Json(json!({"error":{"message":format!("Unknown API route: {path}"),"type":"not_found","code":"unknown_route","path":path}}))).into_response()
}
